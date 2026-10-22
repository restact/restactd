//! In-crate HTTP integration tests.
//!
//! These drive the real axum router (`build_router`) over a real in-process
//! `WasmtimeExecutor` + `MemStore`, using `tower`'s `ServiceExt::oneshot` so no
//! socket is bound. They exercise the protocol layer (`main.rs`) end to end —
//! discovery, the upload/management plane, invocation (function/action),
//! composition, the object data plane, idempotency, async operations, and
//! authorization — which in turn drives the executor (`wasm_exec.rs`) against the
//! project's own example verbs. Tests that need a built artifact (the wasm
//! examples / the JS·Python runners) SKIP gracefully when it is absent, so a
//! fresh checkout still passes `cargo test`; on a built tree they run for real.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, Response, StatusCode};
use tower::ServiceExt;

use crate::coordinator::InProcessCoordinator;
use crate::shared_state::InProcessSharedState;
use crate::store::{MemStore, Store};
use crate::wasm_exec::WasmtimeExecutor;
use crate::AppState;

// ---- artifact locations -------------------------------------------------

/// Repository root (the host crate's manifest dir is `<root>/host`).
fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn artifact(rel: &str) -> PathBuf {
    repo_root().join(rel)
}

fn read_artifact(rel: &str) -> Option<Vec<u8>> {
    std::fs::read(artifact(rel)).ok()
}

const DEMO: &str = "examples/demo/target/wasm32-wasip1/release/demo.wasm";
const WC: &str = "examples/word-count/target/wasm32-wasip1/release/word_count.wasm";
const SUM: &str = "examples/summarize/target/wasm32-wasip1/release/summarize.wasm";
const OBJ: &str = "examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm";
const IDENT: &str = "examples/identity-probe/target/wasm32-wasip1/release/identity_probe.wasm";
const LIFECYCLE: &str = "examples/lifecycle-hook/target/wasm32-wasip1/release/lifecycle_hook.wasm";
// `restact-sdk` (ADR-0036) examples build with plain `cargo build --target
// wasm32-wasip2`, so their artifacts live under wasm32-wasip2/, not wasip1/.
const SDK_WC: &str = "examples/word-count-sdk/target/wasm32-wasip2/release/word_count_sdk.wasm";
const SDK_SUM: &str = "examples/summarize-sdk/target/wasm32-wasip2/release/summarize_sdk.wasm";
const SDK_CLOCK: &str = "examples/clock-probe-sdk/target/wasm32-wasip2/release/clock_probe_sdk.wasm";
const NET: &str = "examples/netizen/target/wasm32-wasip2/release/netizen.wasm";
const JS_RUNNER: &str = "examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";
const PY_RUNNER: &str = "examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm";

/// Skip a test when its required example artifact is absent (fresh checkout). Prints a
/// note so a skipped run is visible, then short-circuits the caller; under
/// `RESTACT_REQUIRE_DEMO=1` the missing artifact panics instead.
macro_rules! require {
    ($opt:expr, $what:expr) => {
        match $opt {
            Some(v) => v,
            None => {
                crate::require_artifact::missing(crate::require_artifact::Artifact::Demo, $what);
                return;
            }
        }
    };
}

// ---- state construction -------------------------------------------------

/// A fresh ephemeral app state (in-memory store, anonymous-only auth).
/// `pub(crate)` so sibling modules' unit tests (e.g. `discovery`, `openapi_doc`)
/// can build a real `AppState` without duplicating the wiring.
pub(crate) fn fresh_state() -> Arc<AppState> {
    let store = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("build executor");
    mk_state(Arc::new(exec), None, Default::default())
}

/// `pub(crate)` so `mcp_facet`'s own unit tests (a sibling module) can build a
/// state with a custom executor (e.g. one holding a registered native verb) —
/// matching `fresh_state`'s own visibility for the same reason.
pub(crate) fn mk_state(
    exec: Arc<dyn crate::executors::Executor>,
    jwt: Option<Vec<u8>>,
    trusted_headers: crate::auth::TrustedHeaders,
) -> Arc<AppState> {
    mk_state_bound(
        exec,
        jwt,
        trusted_headers,
        crate::policy::ObjectBinding::Implicit,
    )
}

/// Like `mk_state`, but with an explicit object-binding mode (ADR-0030) so HTTP
/// tests can exercise the coupled (`auto-create`/`strict`) deploy gate + DELETE
/// cascade.
pub(crate) fn mk_state_bound(
    exec: Arc<dyn crate::executors::Executor>,
    jwt: Option<Vec<u8>>,
    trusted_headers: crate::auth::TrustedHeaders,
    object_binding: crate::policy::ObjectBinding,
) -> Arc<AppState> {
    Arc::new(AppState {
        host_allowlist: crate::origin_guard::HostAllowlist::parse(None).expect("default allowlist"),
        cors_origins: crate::origin_guard::CorsOrigins::Off,
        delegation_enabled: true,
        exec,
        jwt_secret: jwt,
        trusted_headers,
        subject_rules: Default::default(),
        oidc: None,
        shared: Arc::new(InProcessSharedState::new()),
        // Single-node coordinator. Its store is unused by these tests (production
        // shares the executor's store — see `main.rs`); object-write tests use its
        // lock map, schedule tests use the always-wins claim + the live registry.
        coordinator: Arc::new(InProcessCoordinator::new(Arc::new(MemStore::new()))),
        // The readiness/checkpoint-gate store handle (ADR-0050): a MemStore (always
        // ready, supports checkpoint) keeps these in-process tests' behavior unchanged.
        store: Arc::new(MemStore::new()),
        // Tests that exercise SSE end-to-end go through the black-box conformance
        // suite; this in-process helper just needs a bus to satisfy the struct.
        event_bus: Arc::new(crate::events::EventBus::new()),
        wasm_limiter: Arc::new(tokio::sync::Semaphore::new(256)),
        sse_limiter: Arc::new(tokio::sync::Semaphore::new(256)),
        object_binding,
        accessor_dispatch: true,
        lifecycle_hooks: true,
        policy_inheritance: false,
        governed_creation: false,
        secrets_mount: None,
        events_enabled: true,
        process_isolation: false,
        // Schedules/subscriptions (ADR-0045): an isolated in-memory store for the
        // registration records; tests drive sweeps/delivery via the test seams
        // (`fire_due_schedules`/`deliver_event`) — no loops are spawned here.
        regs: Arc::new(crate::registrations::RegState::new(
            Arc::new(crate::store::MemStore::new()),
            true,
            10,
            32,
            32,
            1000,
        )),
        // Admin reset (ADR-0047): off by default; reset tests override via
        // `with_reset_policy` before building any request.
        reset_policy: None,
        reown_policy: None,
        wasm_permits: 256,
        checkpoint_policy: None,
        checkpoint_dir: std::env::temp_dir().join("restact-test-snapshots"),
        checkpoint_seq: AtomicU64::new(0),
        // Operator OpenAPI base (ADR-0055): off by default; tests that need a
        // merged document override via `with_openapi_base` before any router/
        // request holds a second `Arc` reference.
        openapi_base: None,
        sub_token_mint_rate: crate::sub_tokens::MintRateLimiter::new(),
        sub_tokens_enabled: true,
        // ADR-0093: off by default; `mcp_facet`'s own tests override via
        // `with_mcp_enabled` before building any router.
        mcp_enabled: false,
        // ADR-0094: the mediated-egress feature does not exist by default;
        // tests that need it override via `with_egress` before building any
        // router (the `with_mcp_enabled` idiom).
        egress: None,
        secrets_backend: None,
    })
}

/// The same state with a secrets mount + backend in service (ADR-0087 D3), which
/// ADR-0094's splice resolves through. Call BEFORE any router/request holds a
/// second `Arc` reference — the `with_mcp_enabled` idiom below.
pub(crate) fn with_secrets(
    state: Arc<AppState>,
    mount: &str,
    backend: std::sync::Arc<dyn crate::secrets::SecretsBackend>,
) -> Arc<AppState> {
    let mut st = Arc::try_unwrap(state).unwrap_or_else(|_| panic!("state already shared"));
    st.secrets_mount = Some(mount.to_string());
    st.secrets_backend = Some(backend);
    Arc::new(st)
}

/// The same state with mediated egress configured (ADR-0094 tests). Call BEFORE
/// any router/request holds a second `Arc` reference — the `with_mcp_enabled`
/// idiom directly above.
pub(crate) fn with_egress(
    state: Arc<AppState>,
    cfg: std::sync::Arc<crate::egress::EgressConfig>,
) -> Arc<AppState> {
    let mut st = Arc::try_unwrap(state).unwrap_or_else(|_| panic!("state already shared"));
    st.egress = Some(cfg);
    Arc::new(st)
}

/// The same state with a custom registrations backend, swapped in for
/// `mk_state`'s default in-memory `RegState` — schedule/subscription
/// persistence-refusal pins (R3-I1, review-F2.md round 3) need a REAL
/// `FsStore` under `regs.store` so `registrations.json` can be externally
/// corrupted. Call BEFORE any router/request holds a second `Arc` reference
/// — the `with_secrets`/`with_egress` idiom above. `pub(crate)` so
/// `registrations`'s own unit tests can use it (mirrors `mk_state`'s own
/// visibility rationale).
pub(crate) fn with_regs(
    state: Arc<AppState>,
    regs: Arc<crate::registrations::RegState>,
) -> Arc<AppState> {
    let mut st = Arc::try_unwrap(state).unwrap_or_else(|_| panic!("state already shared"));
    st.regs = regs;
    Arc::new(st)
}

/// A fresh ephemeral state with mediated egress configured on BOTH halves a
/// real caller can observe: the `AppState`-level `egress` field (discovery's
/// `mediated-egress`/`llm-connector` tokens, `RouteContext::mediated_call`)
/// AND the underlying `WasmtimeExecutor`'s own `ExecCtx.egress` (T24b.74b's
/// `disallowed-import` upload gate for a component declaring `llm`,
/// `wasm_exec::deploy`) — production wires the identical `Arc<EgressConfig>`
/// into both at boot (`lib.rs`'s `serve()`, `set_egress_config` alongside the
/// `AppState` construction), so a test state built any other way (e.g.
/// `with_egress(fresh_state(), cfg)` alone, which only reaches the
/// `AppState` half) can silently disagree with itself about whether `llm`
/// deploys. `pub(crate)` alongside `with_egress`/`fresh_state`, for the same
/// reason (`discovery`'s own unit tests use it, `mediated_egress_is_advertised_iff_the_feature_exists`'s
/// sibling `llm_connector_token_advertised_iff_the_feature_exists`).
pub(crate) fn fresh_state_egress_configured() -> Arc<AppState> {
    let cfg = match crate::egress::decide_egress_boot(
        Some("api.example.com:443"),
        Some("ws/{ws}/connectors"),
        false,
        true,
        Default::default(),
    ) {
        crate::egress::EgressBoot::On { config, .. } => config,
        other => panic!("expected the feature to configure, got {other:?}"),
    };
    let store = Arc::new(MemStore::new());
    let mut exec = WasmtimeExecutor::new(store).expect("build executor");
    exec.set_egress_config(cfg.clone());
    with_egress(mk_state(Arc::new(exec), None, Default::default()), cfg)
}

/// The same state with the MCP facet enabled (ADR-0093 tests). Call BEFORE any
/// router/request holds a second `Arc` reference. `pub(crate)` so `mcp_facet`'s
/// own unit tests (a sibling module) can reach it, matching `fresh_state`'s own
/// visibility for the same reason.
pub(crate) fn with_mcp_enabled(state: Arc<AppState>) -> Arc<AppState> {
    let mut st = Arc::try_unwrap(state).unwrap_or_else(|_| panic!("state already shared"));
    st.mcp_enabled = true;
    Arc::new(st)
}

/// The same state with `RESTACT_ALLOWED_HOSTS` set to `hosts` (ADR-0117). Call BEFORE any
/// router/request holds a second `Arc` reference. `&["*"]` turns the Host guard off.
pub(crate) fn with_allowed_hosts(state: Arc<AppState>, hosts: &[&str]) -> Arc<AppState> {
    let mut st = Arc::try_unwrap(state).unwrap_or_else(|_| panic!("state already shared"));
    st.host_allowlist = crate::origin_guard::HostAllowlist::parse(Some(&hosts.join(",")))
        .expect("valid test allowlist");
    Arc::new(st)
}

/// The same state with `RESTACT_CORS_ALLOW_ORIGIN` parsed from `raw` (ADR-0117). Call BEFORE
/// any router/request holds a second `Arc` reference.
pub(crate) fn with_cors_origins(state: Arc<AppState>, raw: &str) -> Arc<AppState> {
    let mut st = Arc::try_unwrap(state).unwrap_or_else(|_| panic!("state already shared"));
    st.cors_origins = crate::origin_guard::CorsOrigins::parse(Some(raw));
    Arc::new(st)
}

/// The same state with the admin-reset policy configured (ADR-0047 tests). Call
/// BEFORE any router/request holds a second `Arc` reference.
fn with_reset_policy(state: Arc<AppState>, tokens: &[&str]) -> Arc<AppState> {
    let toks: Vec<String> = tokens.iter().map(|s| s.to_string()).collect();
    let mut st = Arc::try_unwrap(state).unwrap_or_else(|_| panic!("state already shared"));
    st.reset_policy = Some(crate::policy::parse_subjects(&toks));
    Arc::new(st)
}

/// The same state with the admin-reown policy configured (ADR-0111 tests). Call BEFORE any
/// router/request holds a second `Arc` reference.
pub(crate) fn with_reown_policy(state: Arc<AppState>, tokens: &[&str]) -> Arc<AppState> {
    let toks: Vec<String> = tokens.iter().map(|s| s.to_string()).collect();
    let mut st = Arc::try_unwrap(state).unwrap_or_else(|_| panic!("state already shared"));
    st.reown_policy = Some(crate::policy::parse_subjects(&toks));
    Arc::new(st)
}

/// The same state with the admin-checkpoint policy + a fresh snapshot dir
/// configured (ADR-0048 tests). Call BEFORE the state is shared.
fn with_checkpoint_policy(
    state: Arc<AppState>,
    tokens: &[&str],
    dir: &std::path::Path,
) -> Arc<AppState> {
    let toks: Vec<String> = tokens.iter().map(|s| s.to_string()).collect();
    let mut st = Arc::try_unwrap(state).unwrap_or_else(|_| panic!("state already shared"));
    st.checkpoint_policy = Some(crate::policy::parse_subjects(&toks));
    st.checkpoint_dir = dir.to_path_buf();
    Arc::new(st)
}

/// The same state with an operator OpenAPI base document loaded (ADR-0055 tests).
/// Call BEFORE any router/request holds a second `Arc` reference.
fn with_openapi_base(state: Arc<AppState>, base: serde_json::Value) -> Arc<AppState> {
    let mut st = Arc::try_unwrap(state).unwrap_or_else(|_| panic!("state already shared"));
    st.openapi_base = Some(base);
    Arc::new(st)
}

// ---- request/response helpers -------------------------------------------

fn router(state: &Arc<AppState>) -> axum::Router {
    crate::build_router(state.clone(), Vec::new())
}

async fn send(state: &Arc<AppState>, req: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let resp: Response<Body> = router(state).oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, headers, bytes.to_vec())
}

/// GET, body returned as a String.
async fn get(state: &Arc<AppState>, uri: &str) -> (StatusCode, String) {
    let req = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    let (s, _, b) = send(state, req).await;
    (s, String::from_utf8_lossy(&b).to_string())
}

/// POST with a raw body.
async fn post(state: &Arc<AppState>, uri: &str, body: &[u8]) -> (StatusCode, String) {
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .body(Body::from(body.to_vec()))
        .unwrap();
    let (s, _, b) = send(state, req).await;
    (s, String::from_utf8_lossy(&b).to_string())
}

/// POST with an `Authorization: Bearer <token>` header; body returned as String.
async fn post_as(
    state: &Arc<AppState>,
    uri: &str,
    token: &str,
    body: &[u8],
) -> (StatusCode, String) {
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::from(body.to_vec()))
        .unwrap();
    let (s, _, b) = send(state, req).await;
    (s, String::from_utf8_lossy(&b).to_string())
}

/// GET with an `Authorization: Bearer <token>` header; body returned as String.
async fn get_as(state: &Arc<AppState>, uri: &str, token: &str) -> (StatusCode, String) {
    let req = Request::builder()
        .method("GET")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let (s, _, b) = send(state, req).await;
    (s, String::from_utf8_lossy(&b).to_string())
}

/// PUT a JSON object body with a bearer token (data-plane write as a principal).
/// As [`put_json_as`], but returning the response BODY too — for the refusals
/// whose problem document names a `restact_code` and a rule (ADR-0094).
async fn put_json_body(
    state: &Arc<AppState>,
    uri: &str,
    token: &str,
    body: &[u8],
) -> (StatusCode, String) {
    let req = Request::builder()
        .method("PUT")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_vec()))
        .unwrap();
    let (s, _, b) = send(state, req).await;
    (s, String::from_utf8_lossy(&b).to_string())
}

async fn put_json_as(state: &Arc<AppState>, uri: &str, token: &str, body: &[u8]) -> StatusCode {
    let req = Request::builder()
        .method("PUT")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_vec()))
        .unwrap();
    send(state, req).await.0
}

/// Upload a module (component or source) under `query` (the part after
/// `/v1/modules?`), with an optional Content-Type. Returns (status, body).
async fn upload(
    state: &Arc<AppState>,
    query: &str,
    content_type: Option<&str>,
    body: &[u8],
) -> (StatusCode, String) {
    let mut rb = Request::builder()
        .method("POST")
        .uri(format!("/v1/modules?{query}"));
    if let Some(ct) = content_type {
        rb = rb.header(header::CONTENT_TYPE, ct);
    }
    let req = rb.body(Body::from(body.to_vec())).unwrap();
    let (s, _, b) = send(state, req).await;
    (s, String::from_utf8_lossy(&b).to_string())
}

/// Deploy a wasm component under `verb` (+ optional extra query like
/// `&calls=…&kind=…`), asserting a 201. `wall_ms=30000` (restact#281): the fuel
/// tests must be ended by fuel (429), never by the 2 s default wall clock (408) on a loaded box.
async fn deploy_demo(state: &Arc<AppState>, verb_query: &str, bytes: &[u8]) {
    let (s, body) = upload(state, &format!("{verb_query}&wall_ms=30000"), Some("application/wasm"), bytes).await;
    assert_eq!(s, StatusCode::CREATED, "deploy {verb_query} failed: {body}");
}

/// Authenticated wasm deploy (M3: anonymous may not deploy when auth is on).
async fn deploy_demo_as(state: &Arc<AppState>, verb_query: &str, token: &str, bytes: &[u8]) {
    let (s, body) = upload_as(state, &format!("{verb_query}&wall_ms=30000"), token, bytes).await;
    assert_eq!(s, StatusCode::CREATED, "deploy {verb_query} failed: {body}");
}

/// Authenticated source upload (M3), e.g. a `text/javascript`/`text/x-python` verb.
/// restact#342: `wall_ms=30000` on every deploy here; none asserts timing and the 2 s default 408s on a loaded runner.
async fn upload_src_as(
    state: &Arc<AppState>,
    query: &str,
    token: &str,
    media: &str,
    src: &str,
) -> (StatusCode, String) {
    let req = Request::builder()
        .method("POST")
        .uri(format!("/v1/modules?{query}&wall_ms=30000"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, media)
        .body(Body::from(src.as_bytes().to_vec()))
        .unwrap();
    let (s, _, b) = send(state, req).await;
    (s, String::from_utf8_lossy(&b).to_string())
}

/// DELETE a bare object path (the data plane); returns the status.
async fn delete(state: &Arc<AppState>, uri: &str) -> StatusCode {
    let req = Request::builder()
        .method("DELETE")
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    send(state, req).await.0
}

/// Upload a wasm component under `query` as a bearer principal. Returns (status, body).
async fn upload_as(
    state: &Arc<AppState>,
    query: &str,
    token: &str,
    body: &[u8],
) -> (StatusCode, String) {
    let req = Request::builder()
        .method("POST")
        .uri(format!("/v1/modules?{query}"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/wasm")
        .body(Body::from(body.to_vec()))
        .unwrap();
    let (s, _, b) = send(state, req).await;
    (s, String::from_utf8_lossy(&b).to_string())
}

/// DELETE with a bearer token; returns the status (ADR-0060: `DELETE :code` /
/// data-plane deletes as a specific authenticated principal).
async fn delete_as(state: &Arc<AppState>, uri: &str, token: &str) -> StatusCode {
    let req = Request::builder()
        .method("DELETE")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    send(state, req).await.0
}

/// `PUT :verb/code` with a wasm body, as a bearer principal. Returns the status
/// (ADR-0060: exercising the write-ACL / runs-as-owner gate on the code-replace
/// property path).
async fn put_code_as(state: &Arc<AppState>, uri: &str, token: &str, wasm: &[u8]) -> StatusCode {
    let req = Request::builder()
        .method("PUT")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/wasm")
        .body(Body::from(wasm.to_vec()))
        .unwrap();
    send(state, req).await.0
}

/// `PUT :verb/code` with a SOURCE body (`replace_source` — management.rs's
/// content-negotiation on `Content-Type`, ADR-0102 fix-forward S4), as a
/// bearer principal. Returns (status, body).
async fn put_source_code_as(
    state: &Arc<AppState>,
    uri: &str,
    token: &str,
    media: &str,
    src: &str,
) -> (StatusCode, String) {
    let req = Request::builder()
        .method("PUT")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, media)
        .body(Body::from(src.as_bytes().to_vec()))
        .unwrap();
    let (s, _, b) = send(state, req).await;
    (s, String::from_utf8_lossy(&b).to_string())
}

/// A fresh ephemeral state with an explicit object-binding mode (ADR-0030).
/// `pub(crate)` (ADR-0100 D4) so `spans_tests.rs`'s own router-level tests can
/// drive the strict/auto-create deploy gate and DELETE cascade under the
/// capture layer — the same visibility rationale as `mk_state`'s own comment
/// above, extended to this sibling builder.
pub(crate) fn fresh_state_bound(binding: crate::policy::ObjectBinding) -> Arc<AppState> {
    let store = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("build executor");
    mk_state_bound(Arc::new(exec), None, Default::default(), binding)
}

/// A fresh ephemeral state with lifecycle hooks DISABLED (ADR-0035,
/// `RESTACT_LIFECYCLE_HOOKS=off`) — a deployed hook verb never fires on a
/// data-plane mutation and discovery omits the `lifecycle-hooks` feature.
fn fresh_state_no_hooks() -> Arc<AppState> {
    let store = Arc::new(MemStore::new());
    let mut exec = WasmtimeExecutor::new(store).expect("build executor");
    // The kill-switch lives in the executor now (firing happens in the engine);
    // disable it here so this state's hooks are truly inert, matching the AppState
    // flag the discovery document advertises.
    exec.set_hooks_enabled(false);
    let event_bus = exec.event_bus();
    Arc::new(AppState {
        host_allowlist: crate::origin_guard::HostAllowlist::parse(None).expect("default allowlist"),
        cors_origins: crate::origin_guard::CorsOrigins::Off,
        delegation_enabled: true,
        exec: Arc::new(exec),
        jwt_secret: None,
        trusted_headers: Default::default(),
        subject_rules: Default::default(),
        oidc: None,
        shared: Arc::new(InProcessSharedState::new()),
        // Single-node coordinator. Its store is unused by these tests (production
        // shares the executor's store — see `main.rs`); object-write tests use its
        // lock map, schedule tests use the always-wins claim + the live registry.
        coordinator: Arc::new(InProcessCoordinator::new(Arc::new(MemStore::new()))),
        // The readiness/checkpoint-gate store handle (ADR-0050): a MemStore (always
        // ready, supports checkpoint) keeps these in-process tests' behavior unchanged.
        store: Arc::new(MemStore::new()),
        event_bus,
        wasm_limiter: Arc::new(tokio::sync::Semaphore::new(256)),
        sse_limiter: Arc::new(tokio::sync::Semaphore::new(256)),
        object_binding: crate::policy::ObjectBinding::Implicit,
        accessor_dispatch: true,
        lifecycle_hooks: false,
        policy_inheritance: false,
        governed_creation: false,
        secrets_mount: None,
        events_enabled: true,
        process_isolation: false,
        regs: Arc::new(crate::registrations::RegState::new(
            Arc::new(crate::store::MemStore::new()),
            true,
            10,
            32,
            32,
            1000,
        )),
        reset_policy: None,
        reown_policy: None,
        wasm_permits: 256,
        checkpoint_policy: None,
        checkpoint_dir: std::env::temp_dir().join("restact-test-snapshots"),
        checkpoint_seq: AtomicU64::new(0),
        openapi_base: None,
        sub_token_mint_rate: crate::sub_tokens::MintRateLimiter::new(),
        sub_tokens_enabled: true,
        mcp_enabled: false,
        egress: None,
        secrets_backend: None,
    })
}

/// A fresh ephemeral state with eventing DISABLED (the `RESTACT_DISABLE_EVENTS`
/// kill-switch, M5) captured in the AppState flag — WITHOUT mutating the process
/// env, so it can't race a parallel test that expects eventing on (M18.4).
fn fresh_state_no_events() -> Arc<AppState> {
    let store = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("build executor");
    let mut st = mk_state(Arc::new(exec), None, Default::default());
    // `mk_state` just built this Arc, so it is the sole owner — flip the captured
    // flag in place before the state is shared with the router.
    Arc::get_mut(&mut st)
        .expect("sole owner of fresh AppState")
        .events_enabled = false;
    st
}

// =========================================================================
// Discovery
// =========================================================================

#[tokio::test]
async fn healthz_ok() {
    let st = fresh_state();
    let (s, body) = get(&st, "/healthz").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body, "ok\n");
}

#[tokio::test]
async fn discovery_advertises_features_and_default_caps() {
    let st = fresh_state();
    let (s, body) = get(&st, "/.well-known/restact").await;
    assert_eq!(s, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["service"]["version"], crate::EXT_VERSION);
    let feats = v["service"]["features"].as_array().unwrap();
    for want in [
        "data-plane",
        "composition",
        "code-management",
        "object-data-access",
        "object-listing",
        "object-listing-prefix",
        "caller-identity",
    ] {
        assert!(feats.iter().any(|f| f == want), "missing feature {want}");
    }
    // No script runner registered → no source-languages feature, wasm only.
    assert!(!feats.iter().any(|f| f == "source-languages"));
    let accepted = v["service"]["acceptedSourceLanguages"].as_array().unwrap();
    assert!(accepted.iter().any(|a| a == "application/wasm"));
    assert!(v["verbs"].is_array());
}

#[tokio::test]
async fn discovery_lists_deployed_verb_descriptor() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=disc:run&calls=disc:other", &demo).await;
    let (_, body) = get(&st, "/.well-known/restact").await;
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    let verbs = v["verbs"].as_array().unwrap();
    let entry = verbs
        .iter()
        .find(|e| e["route"] == "disc:run")
        .expect("disc:run in discovery");
    assert_eq!(entry["verb"]["kind"], "action");
    assert_eq!(entry["verb"]["sourceMediaType"], "application/wasm");
    // The declared call graph is surfaced with each callee's resolved kind.
    let cg = entry["verb"]["callGraph"].as_array().unwrap();
    assert!(cg.iter().any(|c| c["verb"] == "disc:other"));
}

// ---- ADR-0102: verb description declared at deploy, carried in discovery ---

/// Percent-encode every byte of `s` as `%XX` — a dependency-free stand-in for a
/// URL-encoding crate, exact enough for constructing a `description=` query
/// value from arbitrary UTF-8 text (including multi-byte characters) in these
/// tests.
fn pct_encode_bytes(s: &str) -> String {
    s.bytes().map(|b| format!("%{b:02X}")).collect()
}

/// A SECOND, byte-DISTINCT minimal component, alongside `component_with_no_imports`
/// below (an embedded empty core module — still zero COMPONENT-level
/// imports/exports, so the deploy-time purity / import-allowlist checks are
/// unaffected) — needed wherever a test PUTs new code or rolls back and must
/// be able to tell "the code changed" from "the code didn't" (T5). Every other
/// ADR-0102 test below uses `component_with_no_imports()` directly (defined
/// later in this file — item order doesn't matter within a module) instead of
/// requiring a built `examples/` artifact (fix-forward B2), so these tests run
/// on a bare `cargo test` (fresh checkout, hosted CI's `clippy + unit tests +
/// openapi` job) rather than silently `(skip)`-ing there.
fn desc_component_b() -> Vec<u8> {
    wat::parse_str("(component (core module))")
        .expect("a component with one embedded empty core module must be valid WAT")
}

/// T1 — a declared description is reflected verbatim in `/.well-known/restact`,
/// `…:verb/meta` and `/openapi.json`'s `x-restact-verb`, unredacted (the
/// unauthenticated discovery document carries the SAME text as the
/// authenticated `:meta` read — a description is public documentation of a
/// route discovery already discloses, not a secret like a data-property
/// `default`). `:meta`'s response nests the descriptor under `"verb"` (see
/// `management.rs`'s `("meta", &Method::GET)` arm: `{"route":…,"verb":{…}}`) —
/// read `mv["verb"]["description"]`, not `mv["description"]` (fix-forward B1;
/// precedent: the existing `produces` assertions elsewhere in this file all
/// read `v["verb"]["produces"]`).
#[tokio::test]
async fn deployed_description_reaches_discovery_meta_and_openapi() {
    let component = component_with_no_imports();
    let st = fresh_state();
    deploy_demo(
        &st,
        "verb=desc:withtext&description=Counts%20the%20words.",
        &component,
    )
    .await;

    let (_, disc) = get(&st, "/.well-known/restact").await;
    let dv: serde_json::Value = serde_json::from_str(&disc).unwrap();
    let entry = dv["verbs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["route"] == "desc:withtext")
        .expect("desc:withtext in discovery");
    assert_eq!(entry["verb"]["description"], "Counts the words.", "{disc}");

    let (_, meta) = get(&st, "/v1/desc:withtext/meta").await;
    let mv: serde_json::Value = serde_json::from_str(&meta).unwrap();
    assert_eq!(mv["verb"]["description"], "Counts the words.", "{meta}");

    let req = Request::builder().method("GET").uri("/openapi.json").body(Body::empty()).unwrap();
    let (s, _, body) = send(&st, req).await;
    assert_eq!(s, StatusCode::OK);
    let doc: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        doc["paths"]["/v1/desc:withtext"]["post"]["x-restact-verb"]["description"],
        "Counts the words.",
        "{doc}"
    );
}

/// T2 — when undeclared, the `description` key is ABSENT from all three
/// surfaces: never `null`, never `""`. `:meta` again read under `"verb"`
/// (fix-forward B1).
#[tokio::test]
async fn undeclared_description_is_absent_not_null_or_empty() {
    let component = component_with_no_imports();
    let st = fresh_state();
    deploy_demo(&st, "verb=desc:notext", &component).await;

    let (_, disc) = get(&st, "/.well-known/restact").await;
    let dv: serde_json::Value = serde_json::from_str(&disc).unwrap();
    let entry = dv["verbs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["route"] == "desc:notext")
        .expect("desc:notext in discovery");
    assert!(
        entry["verb"].get("description").is_none(),
        "undeclared must OMIT the field, not carry null/empty: {disc}"
    );

    let (_, meta) = get(&st, "/v1/desc:notext/meta").await;
    let mv: serde_json::Value = serde_json::from_str(&meta).unwrap();
    assert!(mv["verb"].get("description").is_none(), "{meta}");

    let req = Request::builder().method("GET").uri("/openapi.json").body(Body::empty()).unwrap();
    let (_, _, body) = send(&st, req).await;
    let doc: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(
        doc["paths"]["/v1/desc:notext"]["post"]["x-restact-verb"]
            .get("description")
            .is_none(),
        "{doc}"
    );
}

/// T3 — the bound is counted on the STRICTLY UTF-8-decoded byte length
/// (fix-forward S1/S2). Three cases, all against the ADR's own 512×`é` +
/// trailing-`"a"` construction: exactly 1024 bytes (512 × `é`, each 2 UTF-8
/// bytes) deploys; 1025 bytes (the same 512×`é` plus one trailing ASCII `"a"`
/// — 513 CHARACTERS, not 513×`é`) is refused with 400 `invalid-input` and the
/// EXACT detail string the ADR's own bound message produces, and the route
/// never reaches discovery; and non-UTF-8 bytes in the query (`%FF%FE`, an
/// invalid UTF-8 sequence with NO valid decoding at all) are refused rather
/// than silently replaced with U+FFFD (S1 — `strict_decode_description`, not
/// `Query<UploadParams>`'s lossy `serde_urlencoded` path). Also covers
/// `+`/`%2B` form semantics (S1): a literal `+` in the query decodes to a
/// space, and an escaped `%2B` decodes to a literal `+`.
#[tokio::test]
async fn description_bound_is_1024_bytes_after_utf8_decoding() {
    let component = component_with_no_imports();
    let st = fresh_state();

    let exactly_1024 = "é".repeat(512); // 512 * 2 bytes = 1024 bytes, 512 chars
    assert_eq!(exactly_1024.len(), 1024);
    let query = format!(
        "verb=desc:atbound&description={}",
        pct_encode_bytes(&exactly_1024)
    );
    let (s, body) = upload(&st, &query, Some("application/wasm"), &component).await;
    assert_eq!(s, StatusCode::CREATED, "{body}");

    // The ADR's own over-bound construction: 512×`é` (1024 bytes) + one
    // trailing ASCII `"a"` = 1025 bytes, 513 characters.
    let over_bound = format!("{exactly_1024}a");
    assert_eq!(over_bound.len(), 1025);
    assert_eq!(over_bound.chars().count(), 513);
    let query = format!(
        "verb=desc:overbound&description={}",
        pct_encode_bytes(&over_bound)
    );
    let (s, body) = upload(&st, &query, Some("application/wasm"), &component).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body.contains("description exceeds 1024 bytes (got 1025)"),
        "{body}"
    );

    let (_, disc) = get(&st, "/.well-known/restact").await;
    assert!(
        !disc.contains("desc:overbound"),
        "a refused deploy must not reach discovery: {disc}"
    );

    // S1: non-UTF-8 bytes (an invalid UTF-8 sequence, unrecoverable under ANY
    // decoding) are refused, never silently replaced with U+FFFD.
    let (s, body) =
        upload(&st, "verb=desc:badutf8&description=%FF%FE", Some("application/wasm"), &component)
            .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("invalid-input"), "{body}");
    assert!(
        body.contains("not valid UTF-8"),
        "must name the actual defect, not a generic 400: {body}"
    );
    let (_, disc) = get(&st, "/.well-known/restact").await;
    assert!(
        !disc.contains("desc:badutf8"),
        "a refused deploy must not reach discovery: {disc}"
    );

    // S1: form semantics — `+` decodes to a space (applied BEFORE
    // percent-decoding), and `%2B` decodes to a literal `+`.
    deploy_demo(&st, "verb=desc:plus&description=a+b", &component).await;
    let (_, meta) = get(&st, "/v1/desc:plus/meta").await;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&meta).unwrap()["verb"]["description"],
        "a b",
        "{meta}"
    );
    deploy_demo(&st, "verb=desc:pctplus&description=a%2Bb", &component).await;
    let (_, meta) = get(&st, "/v1/desc:pctplus/meta").await;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&meta).unwrap()["verb"]["description"],
        "a+b",
        "{meta}"
    );
}

/// T4 — `description=` (an explicit but empty value) means absent, exactly
/// like a wholly-omitted parameter. `:meta` again read under `"verb"`
/// (fix-forward B1).
#[tokio::test]
async fn empty_description_value_means_absent() {
    let component = component_with_no_imports();
    let st = fresh_state();
    deploy_demo(&st, "verb=desc:empty&description=", &component).await;
    let (_, meta) = get(&st, "/v1/desc:empty/meta").await;
    let mv: serde_json::Value = serde_json::from_str(&meta).unwrap();
    assert!(mv["verb"].get("description").is_none(), "{meta}");
}

// The generated OpenAPI document (ADR-0054): served at the discovery-advertised
// `service.openapi` (`/openapi.json`), it lists one path per deployed verb built
// from the SAME descriptor source + redaction as discovery, maps a function to
// `get` and an action to `post`, and honors `If-None-Match` (304).
#[tokio::test]
async fn openapi_document_lists_verbs_and_conditional_304() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let wc = require!(read_artifact(WC), "word_count.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=api:run", &demo).await; // action
    deploy_demo(&st, "verb=api:wc&kind=function", &wc).await; // function

    // Discovery advertises the location + token.
    let (_, disc) = get(&st, "/.well-known/restact").await;
    let dv: serde_json::Value = serde_json::from_str(&disc).unwrap();
    assert_eq!(dv["service"]["openapi"], "/openapi.json");
    assert!(dv["service"]["features"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f == "openapi-document"));

    // The document itself.
    let req = Request::builder().method("GET").uri("/openapi.json").body(Body::empty()).unwrap();
    let (s, h, body) = send(&st, req).await;
    assert_eq!(s, StatusCode::OK);
    let etag = h.get(header::ETAG).unwrap().to_str().unwrap().to_string();
    let doc: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(doc["openapi"], "3.1.0");
    assert_eq!(doc["info"]["x-restact"]["openapi"], "/openapi.json");
    // A function is a GET, an action a POST, each carrying an x-restact-verb.
    let func = &doc["paths"]["/v1/api:wc"]["get"];
    assert_eq!(func["x-restact-verb"]["kind"], "function");
    assert!(func["operationId"].is_string());
    let action = &doc["paths"]["/v1/api:run"]["post"];
    assert_eq!(action["x-restact-verb"]["kind"], "action");

    // Conditional GET: the returned ETag → 304 Not Modified.
    let req = Request::builder()
        .method("GET")
        .uri("/openapi.json")
        .header(header::IF_NONE_MATCH, &etag)
        .body(Body::empty())
        .unwrap();
    let (s, _, _) = send(&st, req).await;
    assert_eq!(s, StatusCode::NOT_MODIFIED);
}

// An entity-bound (`{id}`) verb's OpenAPI operation must declare a matching
// `parameters` entry — OpenAPI 3.1 requires one for every `{...}` path
// template variable, and a bare unparameterized `{id}` is invalid.
#[tokio::test]
async fn openapi_document_declares_path_parameters_for_entity_bound_verbs() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=docs/{id}:probe&kind=action", &demo).await;

    let req = Request::builder().method("GET").uri("/openapi.json").body(Body::empty()).unwrap();
    let (s, _, body) = send(&st, req).await;
    assert_eq!(s, StatusCode::OK);
    let doc: serde_json::Value = serde_json::from_slice(&body).unwrap();

    let op = &doc["paths"]["/v1/docs/{id}:probe"]["post"];
    assert!(!op.is_null(), "expected /v1/docs/{{id}}:probe in paths, got: {doc}");
    let params = op["parameters"].as_array().expect("parameters array present");
    assert_eq!(params.len(), 1);
    assert_eq!(params[0]["name"], "id");
    assert_eq!(params[0]["in"], "path");
    assert_eq!(params[0]["required"], true);
    assert_eq!(params[0]["schema"]["type"], "string");
}

// A multi-wildcard route (two `{id}` segments in the same object-path
// pattern) must not render the same path-parameter name twice in one path —
// OpenAPI 3.1 forbids that outright. The generator disambiguates the PATH KEY
// (`{id}`, `{id2}`, …) while leaving the canonical route string in
// `x-restact-verb` untouched.
#[tokio::test]
async fn openapi_document_disambiguates_multi_wildcard_routes() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=a/{id}/b/{id}:probe&kind=action", &demo).await;

    let req = Request::builder().method("GET").uri("/openapi.json").body(Body::empty()).unwrap();
    let (s, _, body) = send(&st, req).await;
    assert_eq!(s, StatusCode::OK);
    let doc: serde_json::Value = serde_json::from_slice(&body).unwrap();

    // The path key's two wildcard segments are uniquely named…
    let op = &doc["paths"]["/v1/a/{id}/b/{id2}:probe"]["post"];
    assert!(!op.is_null(), "expected /v1/a/{{id}}/b/{{id2}}:probe in paths, got: {doc}");
    // …and the declared parameters list matches those renamed segments exactly.
    let params = op["parameters"].as_array().expect("parameters array present");
    let names: Vec<&str> = params.iter().map(|p| p["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["id", "id2"]);
    for p in params {
        assert_eq!(p["in"], "path");
        assert_eq!(p["required"], true);
    }
    // The canonical route string feeding the operation's summary/operationId
    // is untouched — still the registry's own `{id}`-for-every-wildcard
    // rendering, only the PATH KEY got disambiguated.
    assert_eq!(op["summary"], "Invoke the action verb a/{id}/b/{id}:probe");
}

// An operator-supplied OpenAPI base document (ADR-0055, RESTACT_OPENAPI_SPEC):
// `/openapi.json` merges it with the live generated parts end to end — the
// base's data-plane path passes through, a live verb route is inserted, and
// info."x-restact" is overwritten with the live service config — with ETag/304
// still working on the MERGED body.
#[tokio::test]
async fn openapi_json_merges_operator_base_with_live_generated_parts() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let base = fresh_state();
    deploy_demo(&base, "verb=api:wc&kind=function", &demo).await;

    let base_doc = serde_json::json!({
        "openapi": "3.1.0",
        "info": {
            "title": "Operator's Library Service",
            "version": "9.9.9",
            "x-restact": { "stale": "operator claim, must be overwritten" },
        },
        "paths": {
            // A pure data-plane path the generator never produces — the whole
            // point of an operator base (ADR-0055).
            "/v1/library/book/{id}": {
                "get": {
                    "operationId": "readBook",
                    "responses": { "200": { "description": "The book." } }
                }
            }
        }
    });
    let st = with_openapi_base(base, base_doc);

    let req = Request::builder().method("GET").uri("/openapi.json").body(Body::empty()).unwrap();
    let (s, h, body) = send(&st, req).await;
    assert_eq!(s, StatusCode::OK);
    let etag = h.get(header::ETAG).unwrap().to_str().unwrap().to_string();
    let doc: serde_json::Value = serde_json::from_slice(&body).unwrap();

    // The base's own info (title/version) survives untouched…
    assert_eq!(doc["info"]["title"], "Operator's Library Service");
    assert_eq!(doc["info"]["version"], "9.9.9");
    // …but x-restact is ALWAYS the live service config, never the stale claim.
    assert_eq!(doc["info"]["x-restact"]["openapi"], "/openapi.json");
    assert!(doc["info"]["x-restact"].get("stale").is_none());

    // The base's data-plane path passes through untouched.
    assert_eq!(doc["paths"]["/v1/library/book/{id}"]["get"]["operationId"], "readBook");

    // The live verb route is inserted beside it, carrying a real x-restact-verb.
    assert_eq!(doc["paths"]["/v1/api:wc"]["get"]["x-restact-verb"]["kind"], "function");

    // ETag/304 machinery still works over the merged body.
    let req = Request::builder()
        .method("GET")
        .uri("/openapi.json")
        .header(header::IF_NONE_MATCH, &etag)
        .body(Body::empty())
        .unwrap();
    let (s, _, _) = send(&st, req).await;
    assert_eq!(s, StatusCode::NOT_MODIFIED);
}

// =========================================================================
// Core invocation (the demo multiplexer)
// =========================================================================

#[tokio::test]
async fn demo_action_count_echo_and_limits() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=demo:run&calls=demo:other", &demo).await;

    let (s, b) = post(&st, "/v1/demo:run", b"count w x y z").await;
    assert_eq!(s, StatusCode::OK);
    assert!(b.contains('4'), "word count body: {b}");

    let (s, b) = post(&st, "/v1/demo:run", b"echo ok").await;
    assert_eq!(s, StatusCode::OK);
    assert!(b.contains("ok"));

    // Resource limits: a memory bomb → 507, an infinite loop → 429 (fuel).
    let (s, _) = post(&st, "/v1/demo:run", b"grow 100").await;
    assert_eq!(s, StatusCode::INSUFFICIENT_STORAGE);
    let (s, _) = post(&st, "/v1/demo:run", b"loop").await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn function_get_etag_and_conditional_304_and_query_input() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=text:wc&kind=function", &demo).await;

    // GET a function reading its input from the body.
    let req = Request::builder()
        .method("GET")
        .uri("/v1/text:wc")
        .body(Body::from(&b"count a b c"[..]))
        .unwrap();
    let (s, h, b) = send(&st, req).await;
    assert_eq!(s, StatusCode::OK);
    assert!(String::from_utf8_lossy(&b).contains('3'));
    let etag = h.get(header::ETAG).unwrap().to_str().unwrap().to_string();

    // If-None-Match with the matching ETag → 304.
    let req = Request::builder()
        .method("GET")
        .uri("/v1/text:wc")
        .header(header::IF_NONE_MATCH, &etag)
        .body(Body::from(&b"count a b c"[..]))
        .unwrap();
    let (s, _, _) = send(&st, req).await;
    assert_eq!(s, StatusCode::NOT_MODIFIED);

    // Query `?input=` carries the body for a browser GET; a present body wins.
    let (s, b) = get(&st, "/v1/text:wc?input=count%20a%20b%20c").await;
    assert_eq!(s, StatusCode::OK);
    assert!(b.contains('3'));
    let req = Request::builder()
        .method("GET")
        .uri("/v1/text:wc?input=count%20a%20b%20c")
        .body(Body::from(&b"count a b"[..]))
        .unwrap();
    let (_, _, b) = send(&st, req).await;
    assert!(
        String::from_utf8_lossy(&b).contains('2'),
        "body should beat query"
    );
}

#[tokio::test]
async fn method_taxonomy_405s() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=t:action", &demo).await; // default action
    deploy_demo(&st, "verb=t:fn&kind=function", &demo).await;

    // POST a function → 405; GET an action → 405.
    let (s, _) = post(&st, "/v1/t:fn", b"count a b c").await;
    assert_eq!(s, StatusCode::METHOD_NOT_ALLOWED);
    let (s, _) = get(&st, "/v1/t:action").await;
    assert_eq!(s, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn bound_verb_ancestor_and_unbound_resolution() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state();
    // {id} pattern, ancestor (defined on `docs`), and unbound (root) verbs.
    deploy_demo(&st, "verb=docs/{id}:wc&kind=function", &demo).await;
    deploy_demo(&st, "verb=docs:ping&kind=function", &demo).await;
    deploy_demo(&st, "verb=:bulkPing", &demo).await;

    let req = Request::builder()
        .method("GET")
        .uri("/v1/docs/42:wc")
        .body(Body::from(&b"echo bound-ok"[..]))
        .unwrap();
    let (_, _, b) = send(&st, req).await;
    assert!(String::from_utf8_lossy(&b).contains("bound-ok"));

    let req = Request::builder()
        .method("GET")
        .uri("/v1/docs/42:ping")
        .body(Body::from(&b"echo ok"[..]))
        .unwrap();
    let (s, _, b) = send(&st, req).await;
    assert_eq!(s, StatusCode::OK);
    assert!(String::from_utf8_lossy(&b).contains("ok"));

    let (s, b) = post(&st, "/v1/:bulkPing", b"echo hey").await;
    assert_eq!(s, StatusCode::OK);
    assert!(b.contains("hey"));
}

#[tokio::test]
async fn unknown_routes_and_nested_addressing() {
    let st = fresh_state();
    // Unknown verb → 404.
    let (s, _) = post(&st, "/v1/no:such", b"x").await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    // Nested verb-property addressing (obj contains another colon) → 501.
    let (s, body) = get(&st, "/v1/a:b:c/code").await;
    assert_eq!(s, StatusCode::NOT_IMPLEMENTED);
    assert!(body.contains("nested"));
}

// =========================================================================
// Upload pipeline
// =========================================================================

#[tokio::test]
async fn upload_rejects_non_component_and_disallowed_imports() {
    let st = fresh_state();
    // Not a component at all → 400 invalid-component.
    let (s, body) = upload(&st, "verb=bad:mod", Some("application/wasm"), b"not wasm").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(body.contains("invalid-component"), "{body}");

    // A component importing wasi:sockets is rejected with 403 disallowed-import.
    if let Some(net) = read_artifact(NET) {
        let (s, body) = upload(&st, "verb=evil:net", Some("application/wasm"), &net).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{body}");
        assert!(body.contains("disallowed-import"));
    } else {
        crate::require_artifact::missing(crate::require_artifact::Artifact::Demo, "netizen.wasm");
    }
}

/// A minimal, single-import wasm COMPONENT built from WAT text: valid enough to
/// pass `compile_code`'s `Component::from_binary` + import-name introspection
/// (ADR-0095's D4 deploy-time purity check reads only DECLARED import names, not
/// a working export), without needing a full example guest crate. Mirrors the
/// `wat::parse_str` technique the invalid-component-proposal probes below
/// already use, applied to import DECLARATION rather than a bad proposal.
fn component_importing(interface: &str) -> Vec<u8> {
    wat::parse_str(format!(r#"(component (import "{interface}" (func)))"#))
        .expect("a component with one bare func import must be valid WAT")
}

/// A component with no imports at all (a `function` that never declares `llm`).
fn component_with_no_imports() -> Vec<u8> {
    wat::parse_str("(component)").expect("an empty component must be valid WAT")
}

#[tokio::test]
async fn deploy_refuses_function_importing_llm_six_cells() {
    // D4 (ADR-0095): a `function`'s DECLARED imports must never include the
    // effectful `rest-act:plugin/llm` typed-connector interface — refused AT
    // DEPLOY (400 forbidden-side-effect), not just at runtime. Six cells:
    // {action, function, view (a function tagged `produces` presentation)} ×
    // {imports llm, does not} — only function×llm and view×llm refuse; `view`
    // is a ROLE tag over the same `VerbKind::Function`, so this also pins that
    // the role tag cannot bypass the VerbKind-based purity check. Egress
    // CONFIGURED throughout — this test is pinning D4's kind-level refusal,
    // not T24b.74b's own separate D8 host-level gate (`upload_refuses_llm_import_disallowed_when_unconfigured`
    // below), so a token-less host can't intercept the "llm should deploy"
    // cells with the wrong refusal reason first.
    let st = fresh_state_egress_configured();
    let with_llm = component_importing("rest-act:plugin/llm@0.1.0");
    let without_llm = component_with_no_imports();
    let view_q = "&produces=application%2Fvnd.restact.ui%2Bjson";

    // action + llm import -> admitted.
    let (s, body) =
        upload(&st, "verb=six/a:probe&kind=action", Some("application/wasm"), &with_llm).await;
    assert_eq!(s, StatusCode::CREATED, "action+llm should deploy: {body}");

    // action + no llm import -> admitted.
    let (s, body) =
        upload(&st, "verb=six/b:probe&kind=action", Some("application/wasm"), &without_llm).await;
    assert_eq!(s, StatusCode::CREATED, "action+no-llm should deploy: {body}");

    // function + llm import -> REFUSED.
    let (s, body) =
        upload(&st, "verb=six/c:probe&kind=function", Some("application/wasm"), &with_llm).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "function+llm must refuse: {body}");
    assert!(body.contains("forbidden-side-effect"), "{body}");

    // function + no llm import -> admitted.
    let (s, body) = upload(&st, "verb=six/d:probe&kind=function", Some("application/wasm"), &without_llm)
        .await;
    assert_eq!(s, StatusCode::CREATED, "function+no-llm should deploy: {body}");

    // view (function + presentation produces) + llm import -> REFUSED.
    let (s, body) = upload(
        &st,
        &format!("verb=six/e:probe&kind=function{view_q}"),
        Some("application/wasm"),
        &with_llm,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "view+llm must refuse: {body}");
    assert!(body.contains("forbidden-side-effect"), "{body}");

    // view + no llm import -> admitted.
    let (s, body) = upload(
        &st,
        &format!("verb=six/f:probe&kind=function{view_q}"),
        Some("application/wasm"),
        &without_llm,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "view+no-llm should deploy: {body}");
}

/// T24b.74b — D8's own upload gate, at the HTTP layer: "a component importing
/// `llm` on a host without the token is refused at upload (`disallowed-import`,
/// the registry's standing rule)." Distinct from the six-cell test above
/// (D4's KIND-level refusal, always active) — this is a HOST-level gate, off
/// only when the host never configured mediated egress at all.
#[tokio::test]
async fn upload_refuses_llm_import_disallowed_when_egress_unconfigured() {
    let st = fresh_state();
    let with_llm = component_importing("rest-act:plugin/llm@0.1.0");

    // Unconfigured host: even an action (D4 would admit it) is refused —
    // 403 disallowed-import, the SAME code/status a `wasi:sockets` import
    // gets from `check_imports` above.
    let (s, body) =
        upload(&st, "verb=d8/a:probe&kind=action", Some("application/wasm"), &with_llm).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{body}");
    assert!(body.contains("disallowed-import"), "{body}");

    // A component that never imports llm is unaffected on the SAME
    // token-less host — the gate is scoped to the `llm` import, not a
    // blanket refusal.
    let without_llm = component_with_no_imports();
    let (s, body) =
        upload(&st, "verb=d8/b:probe&kind=action", Some("application/wasm"), &without_llm).await;
    assert_eq!(s, StatusCode::CREATED, "action+no-llm should deploy: {body}");

    // Configured host: the SAME bytes now deploy.
    let configured = fresh_state_egress_configured();
    let (s, body) = upload(
        &configured,
        "verb=d8/c:probe&kind=action",
        Some("application/wasm"),
        &with_llm,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "action+llm should deploy once configured: {body}");
}

#[tokio::test]
async fn upload_invalid_produces_is_rejected() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state();
    // A `produces` that is not a valid header value → 400 invalid-input.
    let (s, body) = upload(
        &st,
        "verb=bad:prod&produces=not%20a%20media%0Atype",
        Some("application/wasm"),
        &demo,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(body.contains("invalid-input"), "{body}");
}

#[tokio::test]
async fn upload_unsupported_source_language_is_415() {
    let st = fresh_state();
    let (s, body) = upload(
        &st,
        "verb=bog:us&kind=function&lang=text/x-bogus",
        Some("text/x-bogus"),
        b"x",
    )
    .await;
    assert_eq!(s, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert!(body.contains("unsupported-language"), "{body}");
}

// =========================================================================
// Verb-property management plane
// =========================================================================

#[tokio::test]
async fn management_plane_code_policy_meta_lifecycle() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=mgmt:op&kind=function&exec=public", &demo).await;

    // GET :code → 200 + ETag.
    let (s, h, _) = send(
        &st,
        Request::builder()
            .method("GET")
            .uri("/v1/mgmt:op/code")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(h.contains_key(header::ETAG));

    // Conditional GET (If-None-Match: *) → 304.
    let (s, _, _) = send(
        &st,
        Request::builder()
            .method("GET")
            .uri("/v1/mgmt:op/code")
            .header(header::IF_NONE_MATCH, "*")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_MODIFIED);

    // meta / policy reads.
    let (_, b) = get(&st, "/v1/mgmt:op/meta").await;
    assert!(b.contains("\"kind\":\"function\""), "{b}");
    let (_, b) = get(&st, "/v1/mgmt:op/policy").await;
    assert!(b.contains("\"execute\":\"public\""), "{b}");

    // OPTIONS advertises the property's methods.
    let (s, h, _) = send(
        &st,
        Request::builder()
            .method("OPTIONS")
            .uri("/v1/mgmt:op/code")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert!(h
        .get(header::ALLOW)
        .unwrap()
        .to_str()
        .unwrap()
        .contains("PUT"));

    // MOD-E4: OPTIONS discovers the `props` property (GET/PUT) rather than 404-ing.
    let (s, h, _) = send(
        &st,
        Request::builder()
            .method("OPTIONS")
            .uri("/v1/mgmt:op/props")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let allow = h.get(header::ALLOW).unwrap().to_str().unwrap();
    assert!(
        allow.contains("GET") && allow.contains("PUT"),
        "props OPTIONS: {allow}"
    );

    // PUT code with a non-wasm content type → 415 (no runtime for text/plain).
    let (s, _, _) = send(
        &st,
        Request::builder()
            .method("PUT")
            .uri("/v1/mgmt:op/code")
            .header(header::CONTENT_TYPE, "text/plain")
            .body(Body::from(&b"x"[..]))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // PUT code with a fresh component → 204.
    let (s, _, _) = send(
        &st,
        Request::builder()
            .method("PUT")
            .uri("/v1/mgmt:op/code")
            .header(header::CONTENT_TYPE, "application/wasm")
            .body(Body::from(demo.clone()))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);

    // PUT policy: a valid visibility applies (204); an unknown token fails closed (400).
    let (s, _, _) = send(
        &st,
        Request::builder()
            .method("PUT")
            .uri("/v1/mgmt:op/policy")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(&br#"{"execute":"owner"}"#[..]))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _, _) = send(
        &st,
        Request::builder()
            .method("PUT")
            .uri("/v1/mgmt:op/policy")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(&br#"{"execute":"Owner"}"#[..]))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // DELETE code → 204; the verb is then gone (GET :code → 404).
    let (s, _) = send_method(&st, "DELETE", "/v1/mgmt:op/code").await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _) = get(&st, "/v1/mgmt:op/code").await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

/// A `$`-prefixed name is reserved (it is never a client or verb data property), so a props
/// declaration naming one is refused (restact#254 F5): declaring a `final` `$owner` would
/// otherwise make the owner's own restatement of it a 409. Nothing is stored.
#[tokio::test]
async fn management_props_refuses_a_dollar_prefixed_name() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=propz:dollar&kind=function", &demo).await;
    for body in [
        &br#"[{"name":"$owner"}]"#[..],
        &br#"[{"name":"ok"},{"name":"$policy","final":true}]"#[..],
        &br#"{"dataProperties":[{"name":"$x"}]}"#[..],
    ] {
        let (s, _, _) = send(&st, put_json("/v1/propz:dollar/props", body)).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{}", String::from_utf8_lossy(body));
    }
    let (_, b) = get(&st, "/v1/propz:dollar/props").await;
    assert!(!b.contains("$owner") && !b.contains("$policy") && !b.contains("\"ok\""), "{b}");
    let (s, _, _) = send(&st, put_json("/v1/propz:dollar/props", br#"[{"name":"ok"}]"#)).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn management_props_get_put_and_errors() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=propz:op&kind=function", &demo).await;

    // Default: no declared properties.
    let (s, b) = get(&st, "/v1/propz:op/props").await;
    assert_eq!(s, StatusCode::OK);
    assert!(b.contains("dataProperties"), "{b}");

    // PUT a declaration array → 204; read it back.
    let (s, _, _) = send(
        &st,
        Request::builder()
            .method("PUT")
            .uri("/v1/propz:op/props")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(&br#"[{"name":"count","scope":"shared"}]"#[..]))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (_, b) = get(&st, "/v1/propz:op/props").await;
    assert!(b.contains("\"count\""), "{b}");

    // Malformed props body → 400.
    let (s, _, _) = send(
        &st,
        Request::builder()
            .method("PUT")
            .uri("/v1/propz:op/props")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(&b"not json"[..]))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // Unknown property name → 404; disallowed method on a known property → 405.
    let (s, _) = get(&st, "/v1/propz:op/bogus").await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = send_method(&st, "DELETE", "/v1/propz:op/policy").await;
    assert_eq!(s, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn management_on_missing_verb_is_404() {
    let st = fresh_state();
    let (s, _) = get(&st, "/v1/nope:nope/code").await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

// =========================================================================
// Clean examples + composition
// =========================================================================

#[tokio::test]
async fn word_count_and_summarize_composition() {
    let wc = require!(read_artifact(WC), "word_count.wasm");
    let sum = require!(read_artifact(SUM), "summarize.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=docs:wordCount&kind=function", &wc).await;

    let req = Request::builder()
        .method("GET")
        .uri("/v1/docs:wordCount")
        .body(Body::from(&b"the quick brown fox jumps"[..]))
        .unwrap();
    let (s, _, b) = send(&st, req).await;
    assert_eq!(s, StatusCode::OK);
    assert!(String::from_utf8_lossy(&b).contains('5'));

    deploy_demo(&st, "verb=docs:summarize&calls=docs:wordCount", &sum).await;
    let (s, b) = post(&st, "/v1/docs:summarize", b"the quick brown fox jumps").await;
    assert_eq!(s, StatusCode::OK);
    assert!(b.contains("summary (5 words)"), "{b}");
}

#[tokio::test]
async fn composition_errors_surface_frozen_codes() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=demo:run&calls=demo:other", &demo).await;
    deploy_demo(&st, "verb=demo:other", &demo).await;

    // 1-level compose works.
    let (s, b) = post(&st, "/v1/demo:run", b"call demo:other echo hi").await;
    assert_eq!(s, StatusCode::OK);
    assert!(b.contains("via demo:other: hi"), "{b}");

    // Undeclared call → 403 not-declared.
    let (s, b) = post(&st, "/v1/demo:other", b"call demo:run x").await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert!(b.contains("not-declared"), "{b}");

    // A self-cycle → 508 composition-cycle.
    deploy_demo(&st, "verb=loopy:a&calls=loopy:a", &demo).await;
    let (s, b) = post(&st, "/v1/loopy:a", b"call loopy:a echo hi").await;
    assert_eq!(s, StatusCode::LOOP_DETECTED);
    assert!(b.contains("composition-cycle"), "{b}");

    // A sub-verb's CPU exhaustion → 429 cpu-budget.
    let (s, b) = post(&st, "/v1/demo:run", b"call demo:other loop").await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
    assert!(b.contains("cpu-budget"), "{b}");

    // Compose attenuation: compose=deny withholds the capability → 403 forbidden.
    deploy_demo(&st, "verb=noco:run&calls=demo:other&compose=deny", &demo).await;
    let (s, b) = post(&st, "/v1/noco:run", b"call demo:other echo hi").await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert!(b.contains("forbidden"), "{b}");
}

// =========================================================================
// Idempotency + async operations
// =========================================================================

#[tokio::test]
async fn idempotency_key_replays_per_route() {
    // M3: idempotency replay needs a STABLE identity, so it is honored only for an
    // AUTHENTICATED caller (an anonymous key is ignored — see the next test). The
    // verb is deployed by the same authenticated principal that invokes it.
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    deploy_demo_as(&st, "verb=demo:run", &alice, &demo).await;
    deploy_demo_as(&st, "verb=demo:other", &alice, &demo).await;

    let post_key = |uri: &'static str, key: &'static str, body: &'static [u8]| {
        let (st, tok) = (st.clone(), alice.clone());
        async move {
            let req = Request::builder()
                .method("POST")
                .uri(uri)
                .header("idempotency-key", key)
                .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                .body(Body::from(body))
                .unwrap();
            let (_, _, b) = send(&st, req).await;
            String::from_utf8_lossy(&b).to_string()
        }
    };

    assert!(post_key("/v1/demo:run", "K1", b"echo alpha")
        .await
        .contains("alpha"));
    // Same key, different body → replays the original (alpha), not beta.
    assert!(post_key("/v1/demo:run", "K1", b"echo beta")
        .await
        .contains("alpha"));
    // The same key on a DIFFERENT route re-executes (scoped to the route).
    assert!(post_key("/v1/demo:other", "K1", b"echo delta")
        .await
        .contains("delta"));
}

/// M3 — an ANONYMOUS caller's Idempotency-Key is ignored (no stable identity, so
/// replay would let one anonymous caller see/skip another's result). Each request
/// re-executes; on a no-auth server anonymous may still invoke (open default).
#[tokio::test]
async fn idempotency_key_ignored_for_anonymous() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state(); // no auth → open; anonymous may invoke
    deploy_demo(&st, "verb=demo:run", &demo).await;
    let post_key = |key: &'static str, body: &'static [u8]| {
        let st = st.clone();
        async move {
            let req = Request::builder()
                .method("POST")
                .uri("/v1/demo:run")
                .header("idempotency-key", key)
                .body(Body::from(body))
                .unwrap();
            let (_, _, b) = send(&st, req).await;
            String::from_utf8_lossy(&b).to_string()
        }
    };
    assert!(post_key("K1", b"echo alpha").await.contains("alpha"));
    // Same key, different body → RE-EXECUTES (no anonymous replay), so beta wins.
    assert!(post_key("K1", b"echo beta").await.contains("beta"));
}

/// M3 — when auth is configured, an anonymous caller may not MUTATE anything it
/// would own (deploy, `:verb` management write, data-plane write), so it can't seize
/// anonymously-owned/bootstrapped resources. Reads and public action INVOCATION
/// (execute-policy-gated, not owner-gated) stay open.
#[tokio::test]
async fn anonymous_mutations_blocked_when_auth_configured() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);

    // Deploy: anonymous → 401; alice → 201.
    let (s, _) = upload(&st, "verb=pub:run", Some("application/wasm"), &demo).await;
    assert_eq!(
        s,
        StatusCode::UNAUTHORIZED,
        "anonymous deploy must be blocked"
    );
    deploy_demo_as(&st, "verb=pub:run&exec=public", &alice, &demo).await;

    // `:verb` management write (policy) by anonymous → 401.
    assert_eq!(
        send(
            &st,
            put_json("/v1/pub:run/policy", br#"{"execute":"public"}"#)
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED,
        "anonymous :verb management write must be blocked"
    );

    // Data-plane write by anonymous → 401; by alice → ok.
    assert_eq!(
        send(&st, put_json("/v1/thing/1", br#"{"k":"v"}"#)).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(delete(&st, "/v1/thing/1").await, StatusCode::UNAUTHORIZED);
    assert_eq!(
        put_json_as(&st, "/v1/thing/1", &alice, br#"{"k":"v"}"#).await,
        StatusCode::NO_CONTENT
    );

    // Reads stay open for anonymous (default $policy.read = public).
    assert_eq!(
        get(&st, "/v1/thing/1").await.0,
        StatusCode::OK,
        "anonymous read must not be blocked"
    );
    // A public action is still INVOKABLE anonymously (execute is public).
    let (s, b) = post(&st, "/v1/pub:run", b"echo hi").await;
    assert_eq!(
        s,
        StatusCode::OK,
        "public action invokable anonymously: {b}"
    );
}

// =========================================================================
// ADR-0060 — verb redeploy honors the write ACL; policy/deletion are `manage`
// =========================================================================

/// D1 — replacing an EXISTING exact-key registration through `POST /v1/modules`
/// is the same operation `PUT :verb/code` performs through a different
/// interface, and must satisfy the SAME `write` ACL: bob may not hijack alice's
/// verb by re-`POST`ing over it. Neither the ownership nor the code changes.
#[tokio::test]
async fn redeploy_existing_route_requires_write_acl() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    deploy_demo_as(&st, "verb=acl:hij", &alice, &demo).await;

    let code_before = {
        let (s, h, _) = send(
            &st,
            Request::builder()
                .method("GET")
                .uri("/v1/acl:hij/code")
                .header(header::AUTHORIZATION, format!("Bearer {alice}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        h.get(header::ETAG).cloned().expect("code carries an ETag")
    };

    // bob has no write grant on alice's verb -> 403 forbidden.
    let (s, body) = upload_as(&st, "verb=acl:hij", &bob, &demo).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{body}");
    assert!(
        body.contains("\"restact_code\":\"forbidden\""),
        "body: {body}"
    );

    // Ownership is untouched: `:policy` (read is public by default) still names
    // alice as owner.
    let (_, pol) = get_as(&st, "/v1/acl:hij/policy", &alice).await;
    assert!(
        pol.contains("\"owner\":\"alice\""),
        "owner must be unchanged: {pol}"
    );

    // The code was NOT replaced: same ETag as before bob's attempt.
    let (_, h_after, _) = send(
        &st,
        Request::builder()
            .method("GET")
            .uri("/v1/acl:hij/code")
                .header(header::AUTHORIZATION, format!("Bearer {alice}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(
        h_after.get(header::ETAG),
        Some(&code_before),
        "code must not be replaced by a rejected redeploy"
    );
}

/// D1/D2 (owner branch) — the owner re-`POST`ing her own verb is UNCHANGED:
/// today's fresh-deploy semantics apply verbatim, including honoring `exec=`.
#[tokio::test]
async fn redeploy_by_owner_allowed() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    deploy_demo_as(&st, "verb=own:red", &alice, &demo).await;

    // alice re-deploys her own route with `exec=owner` -> 201, new sha reported.
    let (s, body) = upload_as(&st, "verb=own:red&exec=owner", &alice, &demo).await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(v.get("sha256").is_some(), "{body}");

    // `exec=owner` took effect: bob (not owner) may no longer invoke.
    let (s, _) = post_as(&st, "/v1/own:red", &bob, b"echo hi").await;
    assert_eq!(s, StatusCode::FORBIDDEN, "exec=owner honored on owner redeploy");
    let (s, _) = post_as(&st, "/v1/own:red", &alice, b"echo hi").await;
    assert_eq!(s, StatusCode::OK);
}

/// D2 — an authorized non-owner (write-grantee) MAY redeploy, and the
/// replacement preserves the existing policy verbatim (owner + matcher lists
/// unchanged) — a write grant is a code grant, never an ownership transfer.
#[tokio::test]
async fn redeploy_by_write_grantee_allowed_and_preserves_policy() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    deploy_demo_as(&st, "verb=grant:red", &alice, &demo).await;
    assert_eq!(
        put_json_as(
            &st,
            "/v1/grant:red/policy",
            &alice,
            br#"{"write":["owner","sub:bob"]}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );

    let (s, body) = upload_as(&st, "verb=grant:red", &bob, &demo).await;
    assert_eq!(s, StatusCode::CREATED, "{body}");

    // Policy is preserved verbatim: owner is still alice, write still lists both.
    let (_, pol) = get_as(&st, "/v1/grant:red/policy", &alice).await;
    assert!(pol.contains("\"owner\":\"alice\""), "{pol}");
    assert!(pol.contains("sub:bob"), "write grant preserved: {pol}");

    // The invocation now serves bob's freshly-deployed code (still runs).
    let (s, body) = post_as(&st, "/v1/grant:red", &alice, b"echo hi").await;
    assert_eq!(s, StatusCode::OK, "{body}");
}

/// D2 — a non-owner write-grantee may not use a redeploy to shape policy or
/// borrow the owner's execution authority: `exec=` is refused (400
/// invalid-input, a fail-loud rejection of a parameter that would otherwise be
/// silently ignored) and `runs_as=owner` is refused (403 forbidden).
#[tokio::test]
async fn redeploy_grantee_may_not_shape_policy_or_authority() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    deploy_demo_as(&st, "verb=grant:shape", &alice, &demo).await;
    assert_eq!(
        put_json_as(
            &st,
            "/v1/grant:shape/policy",
            &alice,
            br#"{"write":["owner","sub:bob"]}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );

    let (s, body) = upload_as(&st, "verb=grant:shape&exec=owner", &bob, &demo).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("\"restact_code\":\"invalid-input\""), "{body}");

    let (s, body) = upload_as(&st, "verb=grant:shape&runs_as=owner", &bob, &demo).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{body}");
    assert!(body.contains("\"restact_code\":\"forbidden\""), "{body}");
}

/// T5 — description lifecycle (ADR-0102 D3). A POST replacement without the
/// parameter clears a previously-declared description (POST re-declares every
/// deploy-time profile field, exactly like `produces`); `PUT :verb/code`
/// preserves it (code-only paths take no query parameters); rollback keeps the
/// CURRENT description, not the one that was current when the restored code
/// was deployed; and a write-grantee's POST replacement may set it — unlike
/// `exec`/`runs_as`/`invoker`, a description lends no authority.
///
/// Artifact-free (fix-forward B2): two byte-DISTINCT components,
/// `component_with_no_imports()` ("comp A") and `desc_component_b()` ("comp
/// B"), stand in for demo.wasm/word-count.wasm so PUT-`:code` and rollback
/// have something to swap between without a built `examples/` tree. `:meta`'s
/// descriptor is read under `"verb"` throughout (fix-forward B1).
///
/// The rollback target (fix-forward B1) is comp B's hash, not comp A's: by
/// the time rollback is called, comp A bytes are LIVE (redeployed at the
/// "third" step below) — rolling back to the CURRENTLY LIVE hash is not what
/// history holds (history is superseded-version entries; the live triple is
/// never itself in the ring), so `sha256_hex(&comp_a)` 409s there. Comp B's
/// hash IS the right target: `PUT :code` moved live from A to B (pushing A's
/// prior triple to history), then the next POST moved live from B back to A
/// (pushing B's triple to history) — so B is what's actually rollback-able,
/// and rolling to it is also the more informative version of the "keeps the
/// CURRENT description" claim: B was live under desc="second" (the PUT :code
/// step), so a naive implementation that resurrected the description live
/// alongside the restored code would show "second" post-rollback; the fix
/// asserts "third" (whatever is CURRENTLY registered) instead.
#[tokio::test]
async fn description_lifecycle_post_code_and_rollback() {
    let comp_a = component_with_no_imports();
    let comp_b = desc_component_b();
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);

    // Declare, then POST-replace WITHOUT the parameter: cleared.
    deploy_demo_as(&st, "verb=desc:lc&description=first", &alice, &comp_a).await;
    let (_, meta) = get_as(&st, "/v1/desc:lc/meta", &alice).await;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&meta).unwrap()["verb"]["description"],
        "first",
        "{meta}"
    );
    deploy_demo_as(&st, "verb=desc:lc", &alice, &comp_a).await;
    let (_, meta) = get_as(&st, "/v1/desc:lc/meta", &alice).await;
    assert!(
        serde_json::from_str::<serde_json::Value>(&meta).unwrap()["verb"]
            .get("description")
            .is_none(),
        "an omitted description on POST replacement clears it: {meta}"
    );

    // Re-declare, then PUT :verb/code (no query params at all) swapping in
    // comp B's DIFFERENT bytes: description preserved.
    deploy_demo_as(&st, "verb=desc:lc&description=second", &alice, &comp_a).await;
    assert_eq!(
        put_code_as(&st, "/v1/desc:lc/code", &alice, &comp_b).await,
        StatusCode::NO_CONTENT
    );
    let (_, meta) = get_as(&st, "/v1/desc:lc/meta", &alice).await;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&meta).unwrap()["verb"]["description"],
        "second",
        "PUT :verb/code takes no query params and must preserve the description: {meta}"
    );
    let comp_b_sha = crate::store::sha256_hex(&comp_b);

    // Redeploy comp A with a THIRD description (the "current" one at rollback
    // time), then roll back to comp B (the version actually superseded by
    // THIS redeploy, and therefore the one in the history ring — see the
    // fn-level doc comment for why comp A's own hash 409s here instead): the
    // description stays the CURRENT one ("third"), not the one live when comp
    // B was itself live ("second").
    deploy_demo_as(&st, "verb=desc:lc&description=third", &alice, &comp_a).await;
    let (s, body) =
        rollback_as(&st, "/v1/desc:lc/rollback", &alice, &comp_b_sha, None, None).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{body}");
    let (_, meta) = get_as(&st, "/v1/desc:lc/meta", &alice).await;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&meta).unwrap()["verb"]["description"],
        "third",
        "rollback preserves the CURRENTLY REGISTERED description: {meta}"
    );

    // A write-grantee's POST replacement may declare/change the description —
    // it lends no authority, unlike exec/runs_as/invoker.
    assert_eq!(
        put_json_as(
            &st,
            "/v1/desc:lc/policy",
            &alice,
            br#"{"write":["owner","sub:bob"]}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
    // S4: a `PUT :verb/policy` rewrite on a WASM-backed verb (comp A is
    // currently live) goes through `set_policy`'s WASM branch
    // (`manage.rs`'s branch below the source-sha check) — description
    // preserved, the policy write alone changes nothing else.
    let (_, meta) = get_as(&st, "/v1/desc:lc/meta", &alice).await;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&meta).unwrap()["verb"]["description"],
        "third",
        "a policy-only PUT (wasm-backed) must preserve the description: {meta}"
    );
    let (s, body) =
        upload_as(&st, "verb=desc:lc&description=bob%27s%20words", &bob, &comp_a).await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let (_, meta) = get_as(&st, "/v1/desc:lc/meta", &alice).await;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&meta).unwrap()["verb"]["description"],
        "bob's words",
        "a write-grantee may set the description: {meta}"
    );
}

/// S4 (fix-forward) — the description lifecycle over the SOURCE (JS) deploy
/// path: the one an embedder's JS verbs use, and — unlike the wasm path
/// T5 above exercises — untouched by any test before this one, so every
/// source-specific carry-forward site (`replace_source` and `set_policy`'s
/// source branch in `manage.rs`, `deploy_source`'s own record/live
/// construction in `deploy.rs`) survived mutation. POST sets a description;
/// `PUT :verb/policy` (source branch) keeps it; `PUT :verb/code` with a
/// text/javascript body (`replace_source`) keeps it; rollback (re-running
/// `deploy_source` against the CURRENT runner, ADR-0089 D4) keeps the
/// CURRENT one; a POST replacement without the parameter clears it.
#[tokio::test]
async fn description_lifecycle_over_the_js_source_path() {
    if !artifact(JS_RUNNER).exists() {
        require_js_or_skip("js-runner unavailable (ADR-0102 fix-forward S4)");
        return;
    }
    let st = js_auth_state().expect("js runner artifact present (checked above)");
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);

    // POST sets it.
    let v1_src = r#"function invoke(i){ return "v1"; }"#;
    let (s, b) = upload_src_as(
        &st,
        "verb=desc:js&kind=action&lang=text/javascript&description=first",
        &alice,
        "text/javascript",
        v1_src,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (_, meta) = get_as(&st, "/v1/desc:js/meta", &alice).await;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&meta).unwrap()["verb"]["description"],
        "first",
        "{meta}"
    );

    // `PUT :verb/policy` (set_policy's SOURCE branch, manage.rs) keeps it.
    assert_eq!(
        put_json_as(&st, "/v1/desc:js/policy", &alice, br#"{"write":["owner"]}"#).await,
        StatusCode::NO_CONTENT
    );
    let (_, meta) = get_as(&st, "/v1/desc:js/meta", &alice).await;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&meta).unwrap()["verb"]["description"],
        "first",
        "a policy-only PUT (source-backed) must preserve the description: {meta}"
    );

    // `PUT :verb/code` with a DIFFERENT text/javascript body (replace_source,
    // manage.rs) keeps it.
    let v2_src = r#"function invoke(i){ return "v2"; }"#;
    let (s, b) =
        put_source_code_as(&st, "/v1/desc:js/code", &alice, "text/javascript", v2_src).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
    let (_, meta) = get_as(&st, "/v1/desc:js/meta", &alice).await;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&meta).unwrap()["verb"]["description"],
        "first",
        "PUT :verb/code (source) takes no query params and must preserve the description: {meta}"
    );

    // Redeploy v1 again with a NEW ("current") description, then roll back to
    // the v2 source (the one actually in history — v1 is currently LIVE, so
    // its own hash is excluded from the ring by the same
    // `dedupe_live_from_history` invariant T5 relies on): rollback keeps the
    // CURRENT description ("second"), not the one live when v2 was itself
    // live ("first").
    let (s, b) = upload_src_as(
        &st,
        "verb=desc:js&kind=action&lang=text/javascript&description=second",
        &alice,
        "text/javascript",
        v1_src,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let v2_source_sha = crate::store::sha256_hex(v2_src.as_bytes());
    // The history entry's `sha256` is the SHARED RUNNER's hash, not the
    // source's own — read it back from `GET :verb/history` rather than
    // computing it (mirrors `rollback_source_restores_behavior_via_current_runner`'s
    // precedent above; `set_policy`'s doc comment: "a source-backed verb's
    // `sha256` is the SHARED runner").
    let (_, hist) = get_as(&st, "/v1/desc:js/history", &alice).await;
    let hist: serde_json::Value = serde_json::from_str(&hist).unwrap();
    let entry = hist["history"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["sourceSha256"] == v2_source_sha)
        .expect("v2's source hash in the history ring");
    let runner_sha = entry["sha256"].as_str().unwrap().to_string();
    let (s, body) = rollback_as(
        &st,
        "/v1/desc:js/rollback",
        &alice,
        &runner_sha,
        Some(&v2_source_sha),
        Some("text/javascript"),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{body}");
    let (_, b) = post_as(&st, "/v1/desc:js", &alice, b"x").await;
    assert_eq!(b, "v2", "rollback actually restored v2's behavior: {b}");
    let (_, meta) = get_as(&st, "/v1/desc:js/meta", &alice).await;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&meta).unwrap()["verb"]["description"],
        "second",
        "source rollback preserves the CURRENTLY REGISTERED description: {meta}"
    );

    // A POST replacement WITHOUT the parameter clears it (deploy_source's own
    // record/live construction, deploy.rs — POST re-declares every deploy-time
    // profile field for a source verb exactly like a wasm one).
    let (s, b) =
        upload_src_as(&st, "verb=desc:js&kind=action&lang=text/javascript", &alice, "text/javascript", v1_src).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (_, meta) = get_as(&st, "/v1/desc:js/meta", &alice).await;
    assert!(
        serde_json::from_str::<serde_json::Value>(&meta).unwrap()["verb"]
            .get("description")
            .is_none(),
        "an omitted description on POST replacement clears it (source verb too): {meta}"
    );
}

/// D2 — a verb deployed runs-as-owner is replaceable only by its OWNER: a
/// write-grantee may not swap the program under a preserved setuid bit, on
/// EITHER the `POST` redeploy path or `PUT :verb/code`.
#[tokio::test]
async fn runs_as_owner_verb_replaceable_only_by_owner() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    deploy_demo_as(&st, "verb=rao:op&runs_as=owner", &alice, &demo).await;
    assert_eq!(
        put_json_as(&st, "/v1/rao:op/policy", &alice, br#"{"write":["owner","sub:bob"]}"#).await,
        StatusCode::NO_CONTENT
    );

    // bob (write-grantee) may not replace it via either interface.
    let (s, body) = upload_as(&st, "verb=rao:op", &bob, &demo).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(put_code_as(&st, "/v1/rao:op/code", &bob, &demo).await, StatusCode::FORBIDDEN);

    // alice (owner) may replace it via either interface.
    let (s, body) = upload_as(&st, "verb=rao:op&runs_as=owner", &alice, &demo).await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    assert_eq!(put_code_as(&st, "/v1/rao:op/code", &alice, &demo).await, StatusCode::NO_CONTENT);
}

/// D3 — `PUT :verb/policy` is `manage` (owner-only): a `write`-grantee may not
/// touch policy at all — including reassigning `owner` — even though they may
/// redeploy code.
#[tokio::test]
async fn policy_put_is_manage_owner_only() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    deploy_demo_as(&st, "verb=mng:pol", &alice, &demo).await;
    assert_eq!(
        put_json_as(&st, "/v1/mng:pol/policy", &alice, br#"{"write":["owner","sub:bob"]}"#).await,
        StatusCode::NO_CONTENT
    );

    // bob has `write` but not `manage` — every policy PUT is refused, including
    // an attempt to reassign `owner` to himself.
    assert_eq!(
        put_json_as(&st, "/v1/mng:pol/policy", &bob, br#"{"execute":"public"}"#).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        put_json_as(&st, "/v1/mng:pol/policy", &bob, br#"{"owner":"bob"}"#).await,
        StatusCode::FORBIDDEN
    );
    let (_, pol) = get_as(&st, "/v1/mng:pol/policy", &alice).await;
    assert!(pol.contains("\"owner\":\"alice\""), "owner unchanged: {pol}");

    // alice (owner) may still PUT policy.
    assert_eq!(
        put_json_as(&st, "/v1/mng:pol/policy", &alice, br#"{"execute":"public"}"#).await,
        StatusCode::NO_CONTENT
    );
}

/// D3 — `DELETE :verb/code` is `manage` (owner-only): leaving deletion under
/// `write` would leave a delete-then-recreate seizure open (a grantee deletes,
/// then re-`POST`s as a fresh key and becomes the new owner).
#[tokio::test]
async fn code_delete_is_manage_owner_only() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    deploy_demo_as(&st, "verb=mng:del", &alice, &demo).await;
    assert_eq!(
        put_json_as(&st, "/v1/mng:del/policy", &alice, br#"{"write":["owner","sub:bob"]}"#).await,
        StatusCode::NO_CONTENT
    );

    assert_eq!(delete_as(&st, "/v1/mng:del/code", &bob).await, StatusCode::FORBIDDEN);
    assert_eq!(delete_as(&st, "/v1/mng:del/code", &alice).await, StatusCode::NO_CONTENT);
}

/// Compatibility — an anonymous-open (no-auth) host is UNAFFECTED: every
/// registration is anonymous-owned, so an anonymous redeploy always hits the
/// owner branch and `exec=` is honored exactly as before this ADR (regression
/// guard for CI / dev-loop idempotent re-deploy scripts).
#[tokio::test]
async fn anonymous_open_redeploy_unchanged() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state(); // no auth configured -> anonymous-open
    deploy_demo(&st, "verb=anon:red", &demo).await;
    let (s, body) = upload(&st, "verb=anon:red&exec=owner", Some("application/wasm"), &demo).await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let (_, pol) = get(&st, "/v1/anon:red/policy").await;
    assert!(pol.contains("\"owner\":\"anonymous\""), "{pol}");
    assert!(pol.contains("\"execute\":\"owner\""), "exec=owner reset applied: {pol}");
    // The anonymous caller (who matches the anonymous owner) may still invoke.
    let (s, _) = post(&st, "/v1/anon:red", b"echo hi").await;
    assert_eq!(s, StatusCode::OK);
}

/// D1 — a native (host-implemented) verb's registration counts too: shadowing a
/// stock native (anonymous-owned, so unshadowable by a named caller on an auth
/// host) is refused, but an embedder-opened native (`write: public`) accepts a
/// shadow from ANY caller.
///
/// NOTE on the ADR's test-plan wording ("DELETE :code as alice, now the
/// upload's owner, re-exposes the native"): that phrasing is inconsistent with
/// D2, which the ADR's own Decision text pins as load-bearing — "a redeploy
/// grant is a code grant, never an ownership transfer" — so a write-grantee's
/// shadow of an anonymous-owned native stays anonymous-owned (D2's non-owner
/// branch), and alice (not anonymous) can never manage it (D3, manage=owner-only)
/// on an auth-configured host — where anonymous itself may not mutate at all
/// (M3's `deny_anonymous_mutation`). This is the documented residual ("stock
/// natives and bootstrapped verbs are user-immutable on auth hosts... until an
/// embedder or operator opens their policies") applied to a shadowed native, not
/// a gap: implementing the literal wording would require VIOLATING D2. This test
/// asserts the D2-consistent behavior, then separately confirms the underlying
/// upload/native coexistence + re-exposure mechanic (ADR-0052) still works when
/// the deploying/removing caller genuinely matches the native's owner.
#[tokio::test]
async fn native_shadow_requires_native_write_acl() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let noop_handler = || -> crate::wasm_exec::NativeHandler { std::sync::Arc::new(|_ctx| Ok(Vec::new())) };

    // ---- D1 gates a native's exact key exactly like an uploaded one ---------
    let store = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("build executor");
    // A stock native, anonymous-owned — mirrors `sys:objects`'s real registration
    // (`RESTACT_DEMO_NATIVE=1`, lib.rs) without needing a full process bootstrap.
    exec.register_native_verb(
        "sys:objects",
        crate::wasm_exec::NativeVerbSpec::new(
            crate::wasm_exec::VerbKind::Function,
            crate::policy::Policy::default_for("anonymous"),
        ),
        noop_handler(),
    );
    // An embedder-opened native: `write` is `public`, so any caller may shadow it
    // (D1's "an embedder that wants shadowable natives registers them with an
    // open write" — the native itself stays anonymous-OWNED; only `write` opens).
    exec.register_native_verb(
        "pub:native",
        crate::wasm_exec::NativeVerbSpec::new(
            crate::wasm_exec::VerbKind::Function,
            crate::policy::Policy {
                owner: "anonymous".to_string(),
                read: vec![crate::policy::Subject::Public],
                execute: vec![crate::policy::Subject::Public],
                write: vec![crate::policy::Subject::Public],
            },
        ),
        noop_handler(),
    );
    let st = mk_state(Arc::new(exec), Some(TEST_SECRET.to_vec()), Default::default());
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);

    // The stock native's write is owner-only ("anonymous") — alice doesn't match.
    let (s, body) = upload_as(&st, "verb=sys:objects", &alice, &demo).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{body}");

    // The write-open native accepts her shadow.
    deploy_demo_as(&st, "verb=pub:native", &alice, &demo).await;

    // D2: her shadow is a CODE grant only — ownership is preserved verbatim (the
    // native's original "anonymous"), never transferred to the grantee.
    let (_, pol) = get(&st, "/v1/pub:native/policy").await;
    assert!(
        pol.contains("\"owner\":\"anonymous\""),
        "D2: a non-owner shadow must not transfer ownership: {pol}"
    );
    // Consequently alice — a non-owner grantee — may never manage (delete) what
    // she shadowed (D3, manage=owner-only); this is the documented residual.
    assert_eq!(delete_as(&st, "/v1/pub:native/code", &alice).await, StatusCode::FORBIDDEN);

    // ---- The underlying upload/native coexistence + re-exposure mechanic still
    // works (ADR-0052) when the deploying/removing caller genuinely matches the
    // native's owner (an anonymous-open host, where D1 is transparent) --------
    let store2 = Arc::new(MemStore::new());
    let exec2 = WasmtimeExecutor::new(store2).expect("build executor");
    exec2.register_native_verb(
        "pub:native",
        crate::wasm_exec::NativeVerbSpec::new(
            crate::wasm_exec::VerbKind::Function,
            crate::policy::Policy::default_for("anonymous"),
        ),
        noop_handler(),
    );
    let st2 = mk_state(Arc::new(exec2), None, Default::default()); // anonymous-open
    deploy_demo(&st2, "verb=pub:native", &demo).await; // anonymous matches the native's owner
    assert_eq!(delete(&st2, "/v1/pub:native/code").await, StatusCode::NO_CONTENT);
    assert_eq!(
        st2.exec.resolve_kind("pub:native"),
        Some(crate::wasm_exec::VerbKind::Function),
        "native default re-exposed after the shadow is removed"
    );
}

// =========================================================================
// ADR-0089 — verb deployment history and rollback
// =========================================================================

/// `PUT :verb/rollback`-equivalent helper: POST a JSON echo body as a bearer
/// principal. Returns (status, body).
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
    post_as(state, uri, token, body.to_string().as_bytes()).await
}

/// The COMPLETE D3 member set for the `GET :verb/history` response object —
/// used as an allowlist, not a `!body.contains(magic_bytes)` string sniff
/// (security review of PR #71 item 1: `contains("\0asm")` can never fire —
/// JSON string-escapes NUL as the four-character sequence \u0000, so a reviewer's planted `codeBytes`
/// field carrying the real wasm preamble left the old assertion green). Any
/// key on the response NOT in this list — a convenience `code`/`source`
/// member, say — must fail the test loudly.
const HISTORY_RESPONSE_ALLOWED_KEYS: &[&str] = &[
    "route",
    "kind",
    "sha256",
    "sourceSha256",
    "sourceMediaType",
    "owner",
    "deployedBy",
    "firstDeployedAtUnix",
    "codeDeployedAtUnix",
    "history",
];

/// The COMPLETE D1 member set for one `history[]` entry — see
/// `HISTORY_RESPONSE_ALLOWED_KEYS`.
const HISTORY_ENTRY_ALLOWED_KEYS: &[&str] = &[
    "sha256",
    "sourceSha256",
    "sourceMediaType",
    "kind",
    "deployedBy",
    "codeDeployedAtUnix",
    "supersededAtUnix",
];

/// Assert every member of JSON object `v` is in `allowed` — the shape pin
/// that replaces a substring sniff for "this response never carries blob
/// bytes (or anything else undocumented)": bytes can only reach the response
/// through a NEW key, and a new key is exactly what this catches.
fn assert_object_keys_allowlisted(v: &serde_json::Value, allowed: &[&str], what: &str) {
    let obj = v.as_object().unwrap_or_else(|| panic!("{what} is not a JSON object: {v}"));
    for k in obj.keys() {
        assert!(
            allowed.contains(&k.as_str()),
            "{what} carries member '{k}', not in the D3 allowlist {allowed:?} — is this a new \
             field the allowlist needs updating for, or a shape leak (e.g. blob bytes)? {v}"
        );
    }
}

/// D1/D3 — after a code change, `GET :verb/history` reports the current
/// triple + owner + attribution stamps + exactly one ring entry naming the
/// SUPERSEDED version, and BOTH the response object and its entries carry
/// ONLY the documented D3/D1 members — never blob bytes, never a convenience
/// field, pinned by allowlist rather than a substring sniff (PR #71 review
/// item 1).
#[tokio::test]
async fn history_get_returns_triple_owner_stamps_and_ring_never_blob_bytes() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let wc = require!(read_artifact(WC), "word_count.wasm");
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    deploy_demo_as(&st, "verb=hist:a", &alice, &demo).await;
    let demo_sha = crate::store::sha256_hex(&demo);
    assert_eq!(put_code_as(&st, "/v1/hist:a/code", &alice, &wc).await, StatusCode::NO_CONTENT);
    let wc_sha = crate::store::sha256_hex(&wc);

    let (s, b) = get_as(&st, "/v1/hist:a/history", &alice).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let v: serde_json::Value = serde_json::from_str(&b).unwrap();
    // Shape pin (allowlist, not a substring sniff — PR #71 review item 1): the
    // response and every entry carry ONLY documented D3/D1 members, so blob
    // bytes (or any other convenience field) can never ride along undetected.
    assert_object_keys_allowlisted(&v, HISTORY_RESPONSE_ALLOWED_KEYS, "history response");
    assert_eq!(v["route"], "hist:a");
    assert_eq!(v["owner"], "alice");
    assert_eq!(v["sha256"], wc_sha, "the CURRENT triple, after the code change");
    assert_eq!(v["deployedBy"], "alice");
    assert!(v.get("sourceSha256").is_none(), "a wasm verb has no source representation");
    assert!(v["firstDeployedAtUnix"].is_u64());
    assert!(v["codeDeployedAtUnix"].is_u64());
    let hist = v["history"].as_array().expect("history array");
    assert_eq!(hist.len(), 1, "exactly one entry: {hist:?}");
    assert_object_keys_allowlisted(&hist[0], HISTORY_ENTRY_ALLOWED_KEYS, "history entry");
    assert_eq!(hist[0]["sha256"], demo_sha, "the SUPERSEDED (prior) triple");
    assert_eq!(hist[0]["kind"], "action");
    assert_eq!(hist[0]["deployedBy"], "alice");
    assert!(hist[0].get("sourceSha256").is_none());
    assert!(hist[0]["supersededAtUnix"].is_u64());
}

/// D6 — the `verb-history` feature token is advertised, unconditionally,
/// exactly like `identity-invoker` (PR #71 security review item 3: D6 had no
/// test at all).
#[tokio::test]
async fn discovery_advertises_verb_history_feature_token() {
    let st = fresh_state();
    let (_, disc) = get(&st, "/.well-known/restact").await;
    assert!(disc.contains("verb-history"), "{disc}");
}

/// D3 ACL — history is gated on `write`, the same 401/403 split every other
/// management-plane read enforces: anonymous is refused authentication, a
/// non-owner with only (public) `execute` is refused authorization.
#[tokio::test]
async fn history_get_401_anonymous_403_execute_only_principal() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    deploy_demo_as(&st, "verb=hist:acl&exec=public", &alice, &demo).await;

    // Anonymous: unauthenticated -> 401 (auth is configured on this host).
    let (s, _) = get(&st, "/v1/hist:acl/history").await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // bob is neither owner nor write-grantee — default policy's `execute` is
    // public (he COULD invoke the verb) but `write` is owner-only, and D3
    // gates history on `write`, not `execute`.
    let (s, _) = get_as(&st, "/v1/hist:acl/history", &bob).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = post_as(&st, "/v1/hist:acl", &bob, b"echo hi").await;
    assert_eq!(s, StatusCode::OK, "bob CAN execute — history is gated on write, not execute");

    // alice (owner) may read it.
    assert_eq!(get_as(&st, "/v1/hist:acl/history", &alice).await.0, StatusCode::OK);
}

/// PR #71 security review item 7: `GET :verb/history` on a CONCRETE INSTANCE
/// path of a wildcard-defined verb must resolve like `GET :verb/code` does
/// (up the ancestor walk to the effective definition) — not 404 just because
/// no EXACT registration sits at that literal path. Before the fix, `code`
/// 200'd on the instance path while `history` 404'd on the SAME path.
#[tokio::test]
async fn history_get_resolves_a_wildcard_verbs_concrete_instance_path() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let wc = require!(read_artifact(WC), "word_count.wasm");
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    // Defined on the PATTERN, never on a concrete instance.
    deploy_demo_as(&st, "verb=widgets/{id}:poke", &alice, &demo).await;
    let demo_sha = crate::store::sha256_hex(&demo);
    assert_eq!(
        put_code_as(&st, "/v1/widgets/{id}:poke/code", &alice, &wc).await,
        StatusCode::NO_CONTENT,
        "a code change on the PATTERN itself, to give history something to report"
    );

    // `code` GET on a concrete instance resolves (the existing MIN-10 path).
    let (s, _) = get_as(&st, "/v1/widgets/7:poke/code", &alice).await;
    assert_eq!(s, StatusCode::OK, "baseline: code GET already resolves the instance path");

    // `history` GET on the SAME concrete instance must resolve identically —
    // this is what previously 404'd.
    let (s, b) = get_as(&st, "/v1/widgets/7:poke/history", &alice).await;
    assert_eq!(s, StatusCode::OK, "history GET must resolve the instance path like code does: {b}");
    let v: serde_json::Value = serde_json::from_str(&b).unwrap();
    assert_eq!(v["route"], "widgets/{id}:poke", "reports the DEFINING (pattern) route");
    assert_eq!(v["history"].as_array().unwrap().len(), 1);
    assert_eq!(v["history"][0]["sha256"], demo_sha);

    // A route with NO definition anywhere in its ancestry still 404s.
    let (s, _) = get_as(&st, "/v1/gizmos/1:poke/history", &alice).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

/// A policy-only rewrite pushes NOTHING to history (D2): after `PUT
/// :verb/policy`, the ring is still empty and `codeDeployedAtUnix` is
/// unchanged — verified at the HTTP layer, end to end.
#[tokio::test]
async fn history_unaffected_by_a_policy_only_rewrite() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    deploy_demo_as(&st, "verb=hist:pol", &alice, &demo).await;
    let (_, before) = get_as(&st, "/v1/hist:pol/history", &alice).await;
    let before: serde_json::Value = serde_json::from_str(&before).unwrap();

    assert_eq!(
        put_json_as(&st, "/v1/hist:pol/policy", &alice, br#"{"execute":"public"}"#).await,
        StatusCode::NO_CONTENT
    );

    let (_, after) = get_as(&st, "/v1/hist:pol/history", &alice).await;
    let after: serde_json::Value = serde_json::from_str(&after).unwrap();
    assert!(after["history"].as_array().unwrap().is_empty());
    // PR #71 security review item 11: a missing serde_json key indexes as
    // `Value::Null`, so `assert_eq!` alone can pass on BOTH sides silently
    // absent (a bug — the field never populating at all — hiding behind
    // null==null). Pin the values are genuinely PRESENT first.
    assert!(before["codeDeployedAtUnix"].is_u64(), "{before}");
    assert!(before["firstDeployedAtUnix"].is_u64(), "{before}");
    assert!(before["deployedBy"].is_string(), "{before}");
    assert_eq!(after["codeDeployedAtUnix"], before["codeDeployedAtUnix"]);
    assert_eq!(after["firstDeployedAtUnix"], before["firstDeployedAtUnix"]);
    assert_eq!(after["deployedBy"], before["deployedBy"]);
}

/// D4/object-binding — **AMENDMENT (2026-08-12): superseded.** Before the
/// amendment, this test asserted bob's rollback here was `FORBIDDEN` — the
/// coupled-mode object gate's ancestor-ownership requirement blocked ANY
/// non-owner rollback regardless of a registration `write` grant. The
/// downstream owner ruled that finding a defect (M19 T19.40,
/// live-confirmed three independent ways at pin `3b2f222`): it broke the
/// granted-maintainer story ADR-0089 D5's write-gating implies, and left no
/// human remediation path for agent-deployed verbs. The fix exempts
/// `rollback` from the object gate's ancestor-OWNERSHIP branch specifically
/// (rollback can only rebind to a hash triple already recorded in the
/// route's own history, named by an unforgeable expected-echo — it can never
/// introduce code the caller doesn't already have a write grant for, so the
/// object gate's reason for existing, stopping the introduction of new code
/// onto an object the caller doesn't own, doesn't apply to it). This test is
/// RENAMED (was `rollback_is_gated_by_object_binding_independent_of_verb_policy`)
/// and its assertion FLIPPED to pin the new, correct behavior, rather than
/// silently deleting the old one — see the ADR-0089 amendment section for the
/// full rationale. What remains true about `is_verb_mutation` membership is
/// pinned separately, not here:
/// `object_binding_gate_ancestor_ownership_exemption_is_scoped_to_rollback`
/// (below) exercises the gate function directly to show the exemption is
/// narrow — the existence check and the wildcard-rooted (SEC-1) refusal are
/// both UNCHANGED for rollback, and a non-exempt caller (a real deploy) is
/// still refused exactly as before.
#[tokio::test]
async fn rollback_object_binding_ownership_exempt_for_write_grantee() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let wc = require!(read_artifact(WC), "word_count.wasm");
    let store = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("exec");
    let st = mk_state_bound(
        Arc::new(exec),
        Some(TEST_SECRET.to_vec()),
        Default::default(),
        crate::policy::ObjectBinding::AutoCreate,
    );
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    assert_eq!(upload_as(&st, "verb=obr:v&kind=action", &alice, &demo).await.0, StatusCode::CREATED);
    assert_eq!(put_code_as(&st, "/v1/obr:v/code", &alice, &wc).await, StatusCode::NO_CONTENT);
    // Open the verb's OWN write policy to the world — bob's rollback is
    // authorized by THIS grant, not by owning the object.
    let open = Request::builder()
        .method("PUT")
        .uri("/v1/obr:v/policy")
        .header(header::AUTHORIZATION, format!("Bearer {alice}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(&br#"{"write":"public"}"#[..]))
        .unwrap();
    assert_eq!(send(&st, open).await.0, StatusCode::NO_CONTENT);

    let demo_sha = crate::store::sha256_hex(&demo);
    let (s, b) = rollback_as(&st, "/v1/obr:v/rollback", &bob, &demo_sha, None, None).await;
    assert_eq!(
        s,
        StatusCode::NO_CONTENT,
        "bob is write-granted on the verb; the object gate's ancestor-ownership requirement is \
         exempt for rollback in every binding mode (ADR-0089 amendment 2026-08-12): {b}"
    );
}

/// The exemption above (ADR-0089 amendment 2026-08-12) is scoped to exactly
/// ONE branch of `object_binding_gate` — the ancestor-OWNERSHIP mismatch.
/// Every other branch is unaffected for rollback: the Strict-mode
/// missing-ancestor refusal and the wildcard-rooted (SEC-1) refusal both
/// still fire, and the non-exempt (real deploy/property-write) path is
/// completely untouched. Exercised against `object_binding_gate` directly
/// rather than through HTTP: a verb can't actually END UP wildcard-rooted or
/// object-less under a coupled binding mode via the HTTP surface (the
/// deploy-time gate already refuses that registration in the first place —
/// see `strict_binding_gates_wildcard_routes_on_their_concrete_ancestor`), so
/// the only way either shape could meet a rollback in practice is an
/// operator flipping `RESTACT_OBJECT_BINDING` across a restart on a host with
/// pre-existing data — a scenario this pins as a function-level invariant
/// rather than simulating a restart.
#[tokio::test]
async fn object_binding_gate_ancestor_ownership_exemption_is_scoped_to_rollback() {
    use crate::management::{object_binding_gate, GateDecision};

    let store = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("exec");
    let alice = crate::auth::Principal { subject: Some("alice".to_string()), ..Default::default() };
    let bob = crate::auth::Principal { subject: Some("bob".to_string()), ..Default::default() };

    // Alice owns the concrete object; bob owns nothing.
    exec.object_put("gate/one", &alice, Default::default(), None).expect("object_put");

    // Non-exempt (a real deploy/property write, enforce_ancestor_ownership=true):
    // unowned object -> still Reject.
    match object_binding_gate(crate::policy::ObjectBinding::Strict, &exec, &bob, "gate/one:v", true) {
        GateDecision::Reject { status, .. } => assert_eq!(status, StatusCode::FORBIDDEN),
        other => panic!("non-exempt caller must still be refused ownership: {other:?}"),
    }

    // Exempt (rollback, enforce_ancestor_ownership=false): the SAME unowned
    // object -> now Proceed.
    match object_binding_gate(crate::policy::ObjectBinding::Strict, &exec, &bob, "gate/one:v", false) {
        GateDecision::Proceed => {}
        other => panic!("rollback must be exempt from ancestor ownership: {other:?}"),
    }

    // Exempt, but the object doesn't exist at all -> the EXISTENCE gate is
    // untouched, still Reject under Strict.
    match object_binding_gate(crate::policy::ObjectBinding::Strict, &exec, &bob, "gate/missing:v", false) {
        GateDecision::Reject { status, code, .. } => {
            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(code, "object-binding");
        }
        other => panic!("a missing ancestor must still be refused even when exempt: {other:?}"),
    }

    // Exempt, but the route is wildcard-rooted (no concrete ancestor at all)
    // -> SEC-1's outright refusal is untouched.
    match object_binding_gate(crate::policy::ObjectBinding::Strict, &exec, &bob, "{id}:v", false) {
        GateDecision::Reject { status, code, .. } => {
            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(code, "object-binding");
        }
        other => panic!("a wildcard-rooted route must still be refused even when exempt: {other:?}"),
    }

    // The object's owner proceeds regardless of the enforcement flag either way.
    for enforce_ancestor_ownership in [false, true] {
        match object_binding_gate(
            crate::policy::ObjectBinding::Strict,
            &exec,
            &alice,
            "gate/one:v",
            enforce_ancestor_ownership,
        ) {
            GateDecision::Proceed => {}
            other => panic!(
                "the object's owner must proceed regardless of \
                 enforce_ancestor_ownership={enforce_ancestor_ownership}: {other:?}"
            ),
        }
    }
}

/// The exact live-confirmed scenario (downstream: M19 T19.40,
/// Chris-ruled 2026-08-12): under `RESTACT_OBJECT_BINDING=strict`, a
/// non-owner caller holding an ORDINARY registration `write` grant on the
/// verb (not the object, and not a public grant) may roll it back — the
/// exemption holds under `strict`, not just `auto-create` (the previous test
/// above uses `auto-create`; this is the mode the live finding was against).
/// The exemption is narrow: the SAME caller, on the SAME verb, is still
/// refused a REAL code replacement (`PUT :verb/code`) — proving the
/// exemption does not leak from rollback to deployment.
#[tokio::test]
async fn strict_binding_exempts_rollback_but_not_code_deploy_for_write_grantee() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let wc = require!(read_artifact(WC), "word_count.wasm");
    let st = auth_state_bound(crate::policy::ObjectBinding::Strict);
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);

    // Strict requires the object to exist before a verb can be deployed on it.
    assert_eq!(
        put_json_as(&st, "/v1/strictrb/one", &alice, br#"{"title":"alice's"}"#).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        upload_as(&st, "verb=strictrb/one:v&kind=action", &alice, &demo).await.0,
        StatusCode::CREATED
    );
    // Give history something to roll back to.
    assert_eq!(put_code_as(&st, "/v1/strictrb/one:v/code", &alice, &wc).await, StatusCode::NO_CONTENT);
    let demo_sha = crate::store::sha256_hex(&demo);
    // An ORDINARY registration write grant — not public, not object ownership.
    assert_eq!(
        put_json_as(&st, "/v1/strictrb/one:v/policy", &alice, br#"{"write":["owner","sub:bob"]}"#).await,
        StatusCode::NO_CONTENT
    );

    let (s, b) = rollback_as(&st, "/v1/strictrb/one:v/rollback", &bob, &demo_sha, None, None).await;
    assert_eq!(
        s,
        StatusCode::NO_CONTENT,
        "bob holds a write grant on the verb; strict object-binding's ancestor-ownership \
         requirement is exempt for rollback (ADR-0089 amendment 2026-08-12): {b}"
    );

    // The exemption must NOT leak to a real deploy on the same object/verb/caller.
    assert_eq!(
        put_code_as(&st, "/v1/strictrb/one:v/code", &bob, &demo).await,
        StatusCode::FORBIDDEN,
        "a write-granted non-owner must still be refused a real code replacement under strict \
         object-binding — the exemption is rollback-only, never real deploys"
    );
}

/// D4 — the expected-echo TOCTOU rail: a target that does not name an entry
/// CURRENTLY in the ring is refused 409-class, never silently ignored or
/// treated as a no-op. Covers both "never existed" and "existed but the ring
/// already moved past it" (only the newest `HISTORY_LIMIT` are kept).
#[tokio::test]
async fn rollback_stale_echo_refuses_409() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    deploy_demo_as(&st, "verb=rb:stale", &alice, &demo).await;

    // A sha256 that has never appeared in this route's history at all.
    let (s, b) =
        rollback_as(&st, "/v1/rb:stale/rollback", &alice, &"0".repeat(64), None, None).await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");
    assert!(b.contains("\"restact_code\":\"conflict\""), "{b}");

    // The CURRENT sha256 is not a ring entry either (nothing has superseded it
    // yet) — rolling back "to what's already live" is not a valid target.
    let demo_sha = crate::store::sha256_hex(&demo);
    let (s, b) = rollback_as(&st, "/v1/rb:stale/rollback", &alice, &demo_sha, None, None).await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");
}

/// D7 / PR #71 review item 5 — a history entry naming a blob the store no
/// longer has (the EXPECTED state after `/admin/reset` or a partial
/// checkpoint-restore, not a server malfunction) must refuse `409 conflict`
/// with a detail saying the version's bytes are gone — never `500
/// store-error`, which would wrongly read as an operator-fixable fault.
#[tokio::test]
async fn rollback_target_naming_a_purged_blob_is_409_not_500() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let wc = require!(read_artifact(WC), "word_count.wasm");
    let store = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store.clone()).expect("exec");
    let st = mk_state(Arc::new(exec), Some(TEST_SECRET.to_vec()), Default::default());
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);

    deploy_demo_as(&st, "verb=rb:purged", &alice, &demo).await; // v1
    let demo_sha = crate::store::sha256_hex(&demo);
    assert_eq!(put_code_as(&st, "/v1/rb:purged/code", &alice, &wc).await, StatusCode::NO_CONTENT); // v2, pushes v1

    // Corrupt the stored history entry so it names a sha256 that has NO blob
    // in the store at all — simulating the post-reset/partial-restore state
    // D7 says is expected, without needing an actual reset (which would also
    // wipe the deployment record itself).
    let mut rec = store.deployment("rb:purged").unwrap().expect("record exists");
    assert_eq!(rec.history.len(), 1);
    assert_eq!(rec.history[0].sha256, demo_sha);
    let purged_sha = "e".repeat(64);
    rec.history[0].sha256 = purged_sha.clone();
    store.put_deployment(&rec).unwrap();
    assert!(store.get_blob(&purged_sha).unwrap().is_none(), "the purged sha256 truly names no blob");

    let (s, b) = rollback_as(&st, "/v1/rb:purged/rollback", &alice, &purged_sha, None, None).await;
    assert_eq!(s, StatusCode::CONFLICT, "must be 409, not 500 store-error: {b}");
    assert!(b.contains("\"restact_code\":\"conflict\""), "{b}");
    assert!(b.to_lowercase().contains("gone") || b.to_lowercase().contains("missing"), "{b}");
}

/// D4 wasm shape — rollback rebinds `code` to the prior blob and restores
/// OBSERVABLE behavior: invoking the route after rollback behaves like the
/// prior version again, not like the version that superseded it.
#[tokio::test]
async fn rollback_wasm_restores_observable_behavior() {
    let wc = require!(read_artifact(WC), "word_count.wasm");
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    // V1 = word-count, deployed as a function so we can GET it with a body.
    deploy_demo_as(&st, "verb=rb:wasm&kind=function", &alice, &wc).await;
    let invoke = || {
        Request::builder()
            .method("GET")
            .uri("/v1/rb:wasm")
            .header(header::AUTHORIZATION, format!("Bearer {alice}"))
            .body(Body::from(&b"the quick brown fox jumps"[..]))
            .unwrap()
    };
    let (s, _, b) = send(&st, invoke()).await;
    assert_eq!(s, StatusCode::OK);
    assert!(String::from_utf8_lossy(&b).contains('5'), "word count: {}", String::from_utf8_lossy(&b));
    let wc_sha = crate::store::sha256_hex(&wc);

    // V2 = demo, a code replacement on the SAME route (kind stays `function`).
    // demo.wasm doesn't speak word-count's protocol at all under this input, so
    // it need not even return 200 — the point is its behavior visibly differs
    // from word-count's (never "200 + a 5-word count" too).
    assert_eq!(put_code_as(&st, "/v1/rb:wasm/code", &alice, &demo).await, StatusCode::NO_CONTENT);
    let (s2, _, b2) = send(&st, invoke()).await;
    assert!(
        !(s2 == StatusCode::OK && String::from_utf8_lossy(&b2).contains('5')),
        "demo's response must differ from word-count's: {s2} {}",
        String::from_utf8_lossy(&b2)
    );

    // Roll back to V1 (word-count) by its full triple.
    let (s, body) = rollback_as(&st, "/v1/rb:wasm/rollback", &alice, &wc_sha, None, None).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{body}");

    // Observable behavior is restored: word-count's output is back.
    let (s, _, b3) = send(&st, invoke()).await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        String::from_utf8_lossy(&b3).contains('5'),
        "word-count behavior restored after rollback: {}",
        String::from_utf8_lossy(&b3)
    );
}

/// D4 source shape — a source-language verb rolls back to a PRIOR SOURCE,
/// re-run against the CURRENT runner (never a resurrected old runner blob),
/// restoring observable behavior.
#[tokio::test]
async fn rollback_source_restores_behavior_via_current_runner() {
    let st = match js_auth_state() {
        Some(s) => s,
        None => return,
    };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);

    let v1_src = r#"function invoke(i){ return "v1"; }"#;
    let (s, b) =
        upload_src_as(&st, "verb=rb:src&kind=action&lang=text/javascript", &alice, "text/javascript", v1_src)
            .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let v1_sha = crate::store::sha256_hex(v1_src.as_bytes());
    let (s, b) = post_as(&st, "/v1/rb:src", &alice, b"x").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(b, "v1");

    let v2_src = r#"function invoke(i){ return "v2"; }"#;
    let (s, b) = upload_src_as(&st, "verb=rb:src&kind=action&lang=text/javascript", &alice, "text/javascript", v2_src)
        .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (_, b) = post_as(&st, "/v1/rb:src", &alice, b"x").await;
    assert_eq!(b, "v2");

    // The history entry names the SOURCE hash (v1) — echo it, plus the source
    // media type (the full triple D4 requires).
    let (_, hist) = get_as(&st, "/v1/rb:src/history", &alice).await;
    let hist: serde_json::Value = serde_json::from_str(&hist).unwrap();
    let entries = hist["history"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["sourceSha256"], v1_sha);
    assert_eq!(entries[0]["sourceMediaType"], "text/javascript");
    // NOTE: this test cannot distinguish "rollback reads the CURRENT runner
    // registration" from "rollback reads the entry's own (stashed) runner
    // sha256" — only one runner is ever registered here, so the two coincide.
    // The actual never-resurrect proof (PR #71 security review item 4) is
    // `wasm_exec::data::tests::rollback_source_never_reads_the_entrys_runner_sha256`,
    // which corrupts the stored entry's sha256 to a value naming no blob at
    // all and asserts rollback still succeeds.

    let (s, body) = rollback_as(
        &st,
        "/v1/rb:src/rollback",
        &alice,
        entries[0]["sha256"].as_str().unwrap(),
        Some(&v1_sha),
        Some("text/javascript"),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{body}");

    let (_, b) = post_as(&st, "/v1/rb:src", &alice, b"x").await;
    assert_eq!(b, "v1", "source-verb behavior restored after rollback");
}

/// Roll-forward is just another rollback (the Consequences note): rolling back
/// TWICE (once to undo, once to redo) works because a rollback itself pushes
/// the rolled-back-FROM state into history (D2's "pushed like any other code
/// change").
#[tokio::test]
async fn rollback_of_a_rollback_is_just_another_rollback() {
    let wc = require!(read_artifact(WC), "word_count.wasm");
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    deploy_demo_as(&st, "verb=rb:fwd", &alice, &wc).await;
    let wc_sha = crate::store::sha256_hex(&wc);
    assert_eq!(put_code_as(&st, "/v1/rb:fwd/code", &alice, &demo).await, StatusCode::NO_CONTENT);
    let demo_sha = crate::store::sha256_hex(&demo);

    // Roll back to wc.
    let (s, b) = rollback_as(&st, "/v1/rb:fwd/rollback", &alice, &wc_sha, None, None).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
    let (_, code_sha) = {
        let (s, h, _) = send(
            &st,
            Request::builder()
                .method("GET")
                .uri("/v1/rb:fwd/code")
                .header(header::AUTHORIZATION, format!("Bearer {alice}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        (s, h.get(header::ETAG).unwrap().to_str().unwrap().trim_matches('"').to_string())
    };
    assert_eq!(code_sha, wc_sha);

    // demo (the rolled-back-FROM state) is now itself a ring entry — roll
    // "forward" back to it.
    let (_, hist) = get_as(&st, "/v1/rb:fwd/history", &alice).await;
    let hist: serde_json::Value = serde_json::from_str(&hist).unwrap();
    let entries = hist["history"].as_array().unwrap();
    assert!(
        entries.iter().any(|e| e["sha256"] == demo_sha),
        "the rolled-back-from state must itself be in history: {entries:?}"
    );
    let (s, b) = rollback_as(&st, "/v1/rb:fwd/rollback", &alice, &demo_sha, None, None).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
}

/// D5 — a rollback on a runs-as-owner verb is refused to a non-owner
/// write-grantee, mirroring ADR-0060 D3's rule for `PUT :verb/code` exactly.
#[tokio::test]
async fn rollback_runs_as_owner_verb_only_owner_may_roll_back() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let wc = require!(read_artifact(WC), "word_count.wasm");
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    deploy_demo_as(&st, "verb=rb:rao&runs_as=owner", &alice, &demo).await;
    assert_eq!(
        put_json_as(&st, "/v1/rb:rao/policy", &alice, br#"{"write":["owner","sub:bob"]}"#).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(put_code_as(&st, "/v1/rb:rao/code", &alice, &wc).await, StatusCode::NO_CONTENT);
    let demo_sha = crate::store::sha256_hex(&demo);

    let (s, b) = rollback_as(&st, "/v1/rb:rao/rollback", &bob, &demo_sha, None, None).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");

    let (s, b) = rollback_as(&st, "/v1/rb:rao/rollback", &alice, &demo_sha, None, None).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
}

// =========================================================================
// ADR-0109 D6 c — HOOK-CODE-OWNER-ONLY: replacing or rolling back the code of
// a lifecycle hook (a reserved `on…` verb) is owner-only for EVERY caller,
// whatever `$policy` grants and whether or not any token/delegation is in play.
// Each enforcement site is its own test (PUT :verb/code, POST :verb/rollback,
// POST /v1/modules redeploy) so dropping any one guard fails exactly its test.
// Every case runs once per store backend: in-memory always; PostgreSQL when built
// `--features postgres` with `RESTACT_DATABASE_URL` set (else that variant skips).
// =========================================================================

/// Two distinct, valid, deployable components built in-process from WAT, so these
/// security pins need no example artifact (hosted CI's unit-test jobs build none)
/// and can never skip. They have different hashes, which is all the cases need.
fn hook_fixture(variant: u8) -> Vec<u8> {
    let src = if variant == 0 { "(component)" } else { "(component (core module))" };
    wat::parse_str(src).expect("valid WAT component")
}

/// Fixture for one case: alice owns a lifecycle hook (`kind` = hook) or a plain
/// verb, with bob write-granted on its `$policy`; the verb has two history entries.
struct HookCase {
    st: Arc<AppState>,
    alice: String,
    bob: String,
    /// `/v1/<route>` with the route percent-encoded.
    uri: String,
    /// The `POST /v1/modules?…` query that (re)deploys the verb.
    query: String,
    demo: Vec<u8>,
    wc: Vec<u8>,
}

impl HookCase {
    async fn new(st: Arc<AppState>, tag: &str, hook: bool) -> Self {
        let demo = hook_fixture(0);
        let wc = hook_fixture(1);
        let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
        let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
        let (uri, query) = if hook {
            (
                format!("/v1/hk{tag}/%7Bid%7D:onCreate"),
                format!("verb=hk{tag}/{{id}}:onCreate&kind=action&object=allow"),
            )
        } else {
            (format!("/v1/hkctl{tag}:op"), format!("verb=hkctl{tag}:op&kind=action"))
        };
        assert_eq!(upload_as(&st, &query, &alice, &demo).await.0, StatusCode::CREATED);
        assert_eq!(
            put_json_as(&st, &format!("{uri}/policy"), &alice, br#"{"write":["owner","sub:bob"]}"#).await,
            StatusCode::NO_CONTENT,
            "alice grants bob write on {uri}"
        );
        assert_eq!(put_code_as(&st, &format!("{uri}/code"), &alice, &wc).await, StatusCode::NO_CONTENT);
        Self { st, alice, bob, uri, query, demo, wc }
    }
    fn demo_sha(&self) -> String {
        crate::store::sha256_hex(&self.demo)
    }
    /// The hook's current code validator (the `ETag` of `GET …/code`), as alice.
    async fn code_etag(&self) -> String {
        let (s, h, _) = send(
            &self.st,
            Request::builder()
                .method("GET")
                .uri(format!("{}/code", self.uri))
                .header(header::AUTHORIZATION, format!("Bearer {}", self.alice))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        h.get(header::ETAG).expect("ETag on GET code").to_str().unwrap().to_string()
    }
}

async fn hook_put_code_denied_to_write_grantee(st: Arc<AppState>, tag: &str) {
    let c = HookCase::new(st, tag, true).await;
    let before = c.code_etag().await;
    assert_eq!(
        put_code_as(&c.st, &format!("{}/code", c.uri), &c.bob, &c.demo).await,
        StatusCode::FORBIDDEN,
        "a non-owner's PUT :verb/code on a lifecycle hook must be 403 even with a write grant"
    );
    assert_eq!(c.code_etag().await, before, "a refused PUT must leave the hook's code unchanged");
}

/// The instance path (a concrete object under the hook's template) is a separate
/// door: `replace_code` there would shadow-write a registration at the concrete key.
async fn hook_instance_path_denied_to_write_grantee(st: Arc<AppState>, tag: &str) {
    let c = HookCase::new(st, tag, true).await;
    let inst = format!("/v1/hk{tag}/x1:onCreate");
    assert_eq!(
        put_code_as(&c.st, &format!("{inst}/code"), &c.bob, &c.demo).await,
        StatusCode::FORBIDDEN,
        "a non-owner's PUT :verb/code on a hook's instance path must be 403"
    );
    let (s, b) = rollback_as(&c.st, &format!("{inst}/rollback"), &c.bob, &c.demo_sha(), None, None).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "a non-owner's rollback on a hook's instance path must be 403: {b}");
}

async fn hook_rollback_denied_to_write_grantee(st: Arc<AppState>, tag: &str) {
    let c = HookCase::new(st, tag, true).await;
    let before = c.code_etag().await;
    let (s, b) = rollback_as(&c.st, &format!("{}/rollback", c.uri), &c.bob, &c.demo_sha(), None, None).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "a non-owner's rollback of a hook must be 403: {b}");
    assert_eq!(c.code_etag().await, before, "a refused rollback must leave the hook's code unchanged");
}

async fn hook_redeploy_denied_to_write_grantee(st: Arc<AppState>, tag: &str) {
    let c = HookCase::new(st, tag, true).await;
    let before = c.code_etag().await;
    let (s, b) = upload_as(&c.st, &c.query, &c.bob, &c.demo).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "a non-owner's POST redeploy of a hook must be 403: {b}");
    assert_eq!(c.code_etag().await, before, "a refused redeploy must leave the hook's code unchanged");
}

/// The owner is unaffected, and a refused non-owner attempt changes nothing.
async fn hook_owner_may_replace_and_roll_back(st: Arc<AppState>, tag: &str) {
    let c = HookCase::new(st, tag, true).await;
    // A refused attempt first: it must not poison the owner's later success.
    let _ = put_code_as(&c.st, &format!("{}/code", c.uri), &c.bob, &c.demo).await;
    assert_eq!(
        put_code_as(&c.st, &format!("{}/code", c.uri), &c.alice, &c.demo).await,
        StatusCode::NO_CONTENT,
        "the owner's PUT :verb/code on a hook succeeds"
    );
    assert_eq!(put_code_as(&c.st, &format!("{}/code", c.uri), &c.alice, &c.wc).await, StatusCode::NO_CONTENT);
    let (s, b) = rollback_as(&c.st, &format!("{}/rollback", c.uri), &c.alice, &c.demo_sha(), None, None).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "the owner's rollback of a hook succeeds: {b}");
    let (s, b) = upload_as(&c.st, &c.query, &c.alice, &c.demo).await;
    assert_eq!(s, StatusCode::CREATED, "the owner's redeploy of a hook succeeds: {b}");
}

/// Control: an ordinary (non-hook) verb keeps today's behaviour — the same write
/// grant DOES reach its code, by every interface.
async fn plain_verb_write_grantee_unchanged(st: Arc<AppState>, tag: &str) {
    let c = HookCase::new(st, tag, false).await;
    // Head is word_count (alice's setup PUT); history holds demo behind it.
    let (s, b) = rollback_as(&c.st, &format!("{}/rollback", c.uri), &c.bob, &c.demo_sha(), None, None).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "an ordinary write-grantee may still roll back a non-hook verb: {b}");
    assert_eq!(
        put_code_as(&c.st, &format!("{}/code", c.uri), &c.bob, &c.wc).await,
        StatusCode::NO_CONTENT,
        "an ordinary write-grantee may still replace a non-hook verb's code"
    );
    let (s, b) = upload_as(&c.st, &c.query, &c.bob, &c.demo).await;
    assert_eq!(s, StatusCode::CREATED, "an ordinary write-grantee may still redeploy a non-hook verb: {b}");
}

#[tokio::test]
async fn hook_put_code_owner_only_mem() {
    hook_put_code_denied_to_write_grantee(auth_state(), "mem").await;
}
#[tokio::test]
async fn hook_instance_path_owner_only_mem() {
    hook_instance_path_denied_to_write_grantee(auth_state(), "mem").await;
}
#[tokio::test]
async fn hook_rollback_owner_only_mem() {
    hook_rollback_denied_to_write_grantee(auth_state(), "mem").await;
}
#[tokio::test]
async fn hook_redeploy_owner_only_mem() {
    hook_redeploy_denied_to_write_grantee(auth_state(), "mem").await;
}
#[tokio::test]
async fn hook_owner_replace_and_rollback_mem() {
    hook_owner_may_replace_and_roll_back(auth_state(), "mem").await;
}
#[tokio::test]
async fn hook_control_plain_verb_unchanged_mem() {
    plain_verb_write_grantee_unchanged(auth_state(), "mem").await;
}

/// The PostgreSQL-backed `AppState`: `None` (skip, loudly) unless
/// `RESTACT_DATABASE_URL` is set — the same posture as `scripts/postgres-test.sh`.
#[cfg(feature = "postgres")]
fn pg_auth_state() -> Option<Arc<AppState>> {
    let url = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty())?;
    let pg = {
        // `connect_options` reads this process-global; serialize with `pg::tests`.
        let _g = crate::pg::tests::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("RESTACT_PG_ALLOW_PLAINTEXT", "1");
        crate::pg::connect(&url).expect("connect postgres")
    };
    let exec = WasmtimeExecutor::new(pg.store).expect("exec");
    Some(mk_state(Arc::new(exec), Some(TEST_SECRET.to_vec()), Default::default()))
}

/// Unique per run: a persistent database never sees a route collision.
#[cfg(feature = "postgres")]
fn pg_tag() -> String {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("pg{}x{}", std::process::id(), n)
}

#[cfg(feature = "postgres")]
macro_rules! hook_pg_case {
    ($name:ident, $scenario:ident) => {
        #[tokio::test(flavor = "multi_thread")]
        async fn $name() {
            let Some(st) = pg_auth_state() else {
                assert!(
                    std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                    "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
                );
                eprintln!("SKIP {}: RESTACT_DATABASE_URL unset", stringify!($name));
                return;
            };
            $scenario(st, &pg_tag()).await;
        }
    };
}
#[cfg(feature = "postgres")]
hook_pg_case!(hook_put_code_owner_only_pg, hook_put_code_denied_to_write_grantee);
#[cfg(feature = "postgres")]
hook_pg_case!(hook_instance_path_owner_only_pg, hook_instance_path_denied_to_write_grantee);
#[cfg(feature = "postgres")]
hook_pg_case!(hook_rollback_owner_only_pg, hook_rollback_denied_to_write_grantee);
#[cfg(feature = "postgres")]
hook_pg_case!(hook_redeploy_owner_only_pg, hook_redeploy_denied_to_write_grantee);
#[cfg(feature = "postgres")]
hook_pg_case!(hook_owner_replace_and_rollback_pg, hook_owner_may_replace_and_roll_back);
#[cfg(feature = "postgres")]
hook_pg_case!(hook_control_plain_verb_unchanged_pg, plain_verb_write_grantee_unchanged);

/// restact#378 / ADR-0028 amendment L7: PostgreSQL pages come back in BYTE order, as Mem and
/// Fs do. The `postgres:16` image's `en_US.utf8` collation orders case- and
/// punctuation-insensitively, so `ws-a` would land between `WS/a` and `ws/1`.
#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn pg_lp_listing_is_byte_ordered() {
    let Some(st) = pg_auth_state() else {
        assert!(
            std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
            "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
        );
        eprintln!("SKIP pg_lp_listing_is_byte_ordered: RESTACT_DATABASE_URL unset");
        return;
    };
    let tag = pg_tag();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    // (path as written in the URL, path as listed)
    let rows: [(&str, String); 6] = [
        ("WS/a", format!("{tag}/WS/a")),
        ("ws-a", format!("{tag}/ws-a")),
        ("ws/1", format!("{tag}/ws/1")),
        ("ws/A", format!("{tag}/ws/A")),
        ("ws/a", format!("{tag}/ws/a")),
        ("ws/%C3%A9", format!("{tag}/ws/\u{e9}")),
    ];
    for (url_tail, _) in &rows {
        let s = put_json_as(&st, &format!("/v1/{tag}/{url_tail}"), &alice, br#"{"k":"v"}"#).await;
        assert_eq!(s, StatusCode::NO_CONTENT, "seed {url_tail}");
    }
    let want: Vec<String> = rows.iter().map(|(_, p)| p.clone()).collect();
    let mut sorted = want.clone();
    sorted.sort();
    assert_eq!(want, sorted, "fixture is in byte order");

    // Collect first, delete always, assert after: the shared database must be left as found.
    let mut results: Vec<(String, Vec<String>)> = Vec::new();
    let (s, b) = get_as(&st, &format!("/v1?prefix={tag}/"), &alice).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    results.push(("whole listing".into(), listing_paths(&b)));

    let mut walked: Vec<String> = Vec::new();
    let mut token: Option<String> = None;
    for _ in 0..10 {
        let uri = match &token {
            None => format!("/v1?prefix={tag}/&pageSize=2"),
            Some(t) => format!("/v1?prefix={tag}/&pageSize=2&pageToken={t}"),
        };
        let (s, b) = get_as(&st, &uri, &alice).await;
        assert_eq!(s, StatusCode::OK, "{b}");
        walked.extend(listing_paths(&b));
        let v: serde_json::Value = serde_json::from_str(&b).unwrap();
        match v["nextPageToken"].as_str() {
            Some(t) => token = Some(t.to_string()),
            None => break,
        }
    }
    results.push(("pageSize=2 walk".into(), walked));

    let (s, b) = get_as(&st, &format!("/v1?prefix={tag}/ws/"), &alice).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    results.push(("ws/ subtree".into(), listing_paths(&b)));

    for (url_tail, _) in &rows {
        let s = delete_as(&st, &format!("/v1/{tag}/{url_tail}"), &alice).await;
        assert!(s.is_success(), "cleanup {url_tail}: {s}");
    }

    assert_eq!(results[0].1, want, "{}", results[0].0);
    assert_eq!(results[1].1, want, "{}", results[1].0);
    let ws_sub: Vec<String> = want.iter().filter(|p| p.contains("/ws/")).cloned().collect();
    assert_eq!(
        ws_sub,
        [
            format!("{tag}/ws/1"),
            format!("{tag}/ws/A"),
            format!("{tag}/ws/a"),
            format!("{tag}/ws/\u{e9}")
        ]
    );
    assert_eq!(results[2].1, ws_sub, "{} excludes ws-a", results[2].0);
}

/// D5 — a rollback on an invoker-granted verb is refused to a non-owner
/// write-grantee, mirroring ADR-0084's D3 extension of the same rule.
#[tokio::test]
async fn rollback_invoker_grant_verb_only_owner_may_roll_back() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let wc = require!(read_artifact(WC), "word_count.wasm");
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    deploy_demo_as(&st, "verb=rb:inv&invoker=1", &alice, &demo).await;
    assert_eq!(
        put_json_as(&st, "/v1/rb:inv/policy", &alice, br#"{"write":["owner","sub:bob"]}"#).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(put_code_as(&st, "/v1/rb:inv/code", &alice, &wc).await, StatusCode::NO_CONTENT);
    let demo_sha = crate::store::sha256_hex(&demo);

    let (s, b) = rollback_as(&st, "/v1/rb:inv/rollback", &bob, &demo_sha, None, None).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");

    let (s, b) = rollback_as(&st, "/v1/rb:inv/rollback", &alice, &demo_sha, None, None).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
}

/// D5 positive case — an ordinary write-grantee (no runs-as-owner / invoker
/// grant in play) MAY roll back, exactly as they may `PUT :verb/code`; the
/// rollback preserves the verb's policy verbatim (never a policy channel).
#[tokio::test]
async fn rollback_by_ordinary_write_grantee_allowed_and_preserves_policy() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let wc = require!(read_artifact(WC), "word_count.wasm");
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    deploy_demo_as(&st, "verb=rb:grant", &alice, &demo).await;
    assert_eq!(
        put_json_as(&st, "/v1/rb:grant/policy", &alice, br#"{"write":["owner","sub:bob"]}"#).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(put_code_as(&st, "/v1/rb:grant/code", &alice, &wc).await, StatusCode::NO_CONTENT);
    let demo_sha = crate::store::sha256_hex(&demo);

    let (s, b) = rollback_as(&st, "/v1/rb:grant/rollback", &bob, &demo_sha, None, None).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{b}");

    let (_, pol) = get_as(&st, "/v1/rb:grant/policy", &alice).await;
    assert!(pol.contains("\"owner\":\"alice\""), "owner unchanged by rollback: {pol}");
    assert!(
        pol.contains("\"sub:bob\""),
        "the write grant itself is untouched by rollback: {pol}"
    );
}

/// D5 — anonymous is refused authentication (401), same split as every other
/// mutating property write on an auth-configured host.
#[tokio::test]
async fn rollback_anonymous_401() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let wc = require!(read_artifact(WC), "word_count.wasm");
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    deploy_demo_as(&st, "verb=rb:anon", &alice, &demo).await;
    assert_eq!(put_code_as(&st, "/v1/rb:anon/code", &alice, &wc).await, StatusCode::NO_CONTENT);
    let demo_sha = crate::store::sha256_hex(&demo);

    let (s, b) =
        post(&st, "/v1/rb:anon/rollback", serde_json::json!({ "sha256": demo_sha }).to_string().as_bytes())
            .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "{b}");
}

/// D4 — rollback is metered like any deploy (MOD-D1): it debits the SAME
/// `DEPLOY_FUEL` cost as `POST /v1/modules` / `PUT :verb/code`, and an
/// over-quota caller is refused before the rebind runs (429, `quota`).
#[tokio::test]
async fn rollback_is_quota_metered_like_any_deploy() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let wc = require!(read_artifact(WC), "word_count.wasm");
    let store = Arc::new(MemStore::new());
    let mut exec = WasmtimeExecutor::new(store).expect("exec");
    // Exactly 3 deploy-class operations (each debits one `DEPLOY_FUEL`) fit
    // under this cap; a 4th is refused.
    exec.set_quotas(Some(150_000_000), None);
    let st = mk_state(Arc::new(exec), Some(TEST_SECRET.to_vec()), Default::default());
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);

    deploy_demo_as(&st, "verb=rb:quota", &alice, &demo).await; // 1st: usage 50M
    let demo_sha = crate::store::sha256_hex(&demo);
    assert_eq!(put_code_as(&st, "/v1/rb:quota/code", &alice, &wc).await, StatusCode::NO_CONTENT); // 2nd: 100M

    // 3rd deploy-class op: rollback to demo — still under the 150M cap.
    let (s, b) = rollback_as(&st, "/v1/rb:quota/rollback", &alice, &demo_sha, None, None).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{b}");

    // 4th: usage is now 150M == cap -> the NEXT deploy-class op is refused,
    // even though the echo itself is otherwise valid (wc is back in history).
    let wc_sha = crate::store::sha256_hex(&wc);
    let (s, b) = rollback_as(&st, "/v1/rb:quota/rollback", &alice, &wc_sha, None, None).await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS, "{b}");
    assert!(b.contains("\"restact_code\":\"quota\""), "{b}");
}

// =========================================================================
// ADR-0079 — a FRESH exact key under a foreign object path
//
// ADR-0060 D1 gates verb REPLACEMENT (an existing exact key). A fresh exact key
// is first-deployer-owns by design, and D1's Consequences record the residual:
// on an auth host under the DEFAULT `implicit` binding, any authenticated caller
// may define a new verb anywhere in the route namespace, including under another
// principal's object paths. These tests pin, in both directions, WHERE that
// authorization actually lives — the coupled object-binding gate (ADR-0030) —
// and answer the wildcard question: a `{id}`-bearing route is gated on its
// DEEPEST CONCRETE ANCESTOR, so a wildcard-rooted engine verb IS covered.
// =========================================================================

/// An HS256-auth state with an explicit object-binding mode (ADR-0030): the
/// two-principal, coupled-mode combination the fresh-key question lives in.
fn auth_state_bound(binding: crate::policy::ObjectBinding) -> Arc<AppState> {
    let store = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("exec");
    mk_state_bound(
        Arc::new(exec),
        Some(TEST_SECRET.to_vec()),
        Default::default(),
        binding,
    )
}

/// The residual, pinned as behavior — NOT an endorsement. Under `implicit` (the
/// default), verbs and object data are independent planes: object ownership is
/// not consulted at deploy, so bob may define a FRESH key under alice's object
/// path. If this ever flips, `implicit` has silently become coupled and both
/// ADR-0030 and ADR-0060's Consequences need rewriting — so the assertion is a
/// drift guard on a documented, deliberate decoupling, and the test name says so.
#[tokio::test]
async fn implicit_binding_does_not_gate_a_fresh_key_on_a_foreign_object() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state_bound(crate::policy::ObjectBinding::Implicit);
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    // Alice owns the object; she has NOT deployed this verb name on it.
    assert_eq!(
        put_json_as(&st, "/v1/ws/alicews", &alice, br#"{"title":"alice"}"#).await,
        StatusCode::NO_CONTENT
    );
    let (s, body) = upload_as(&st, "verb=ws/alicews:evil&kind=action", &bob, &demo).await;
    assert_eq!(
        s,
        StatusCode::CREATED,
        "implicit binding is an UNCOUPLED plane by design: {body}"
    );
    // And bob owns what he defined — the confused-deputy shape the downstream
    // report describes (a client that enumerates verbs on alice's object will
    // offer bob's verb, which then runs with the *invoker's* authority).
    let (_, pol) = get_as(&st, "/v1/ws/alicews:evil/policy", &bob).await;
    assert!(pol.contains("\"owner\":\"bob\""), "{pol}");
    // Note what is NOT reachable this way: the verb runs as its caller, and the
    // object capability is ACL-checked against that caller, so defining the verb
    // grants bob no read of alice's data by itself.
}

/// `strict` closes it for a CONCRETE route: the deploy is authorized against the
/// object the route binds to. Two distinct refusals, one per object state.
#[tokio::test]
async fn strict_binding_refuses_a_fresh_key_under_a_foreign_object() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state_bound(crate::policy::ObjectBinding::Strict);
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    // A neutral object path (no principal name in it) so the no-oracle
    // assertion below is about the RESPONSE, not about the path bob supplied.
    assert_eq!(
        put_json_as(&st, "/v1/hq/one", &alice, br#"{"title":"alice's"}"#).await,
        StatusCode::NO_CONTENT
    );
    // (a) The object exists and bob does not own it -> 403 forbidden.
    let (s, body) = upload_as(&st, "verb=hq/one:evil&kind=action", &bob, &demo).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{body}");
    assert!(body.contains("\"restact_code\":\"forbidden\""), "{body}");
    // The refusal does not name the owner (no owner/existence oracle, SEC-4).
    assert!(!body.contains("alice"), "403 must not name the owner: {body}");
    // (b) A deeper path whose object does not exist -> 409 object-binding. Bob
    // cannot squat a not-yet-created page under alice's workspace either.
    let (s, body) = upload_as(&st, "verb=hq/one/pages/p1:evil&kind=action", &bob, &demo).await;
    assert_eq!(s, StatusCode::CONFLICT, "{body}");
    assert!(body.contains("\"restact_code\":\"object-binding\""), "{body}");
    // Neither attempt registered anything.
    assert_eq!(
        get(&st, "/v1/hq/one:evil/code").await.0,
        StatusCode::NOT_FOUND
    );
    // Alice, the object's owner, may define verbs on it — the gate is ownership,
    // not a blanket refusal.
    assert_eq!(
        upload_as(&st, "verb=hq/one:ok&kind=action", &alice, &demo)
            .await
            .0,
        StatusCode::CREATED
    );
}

/// THE wildcard answer. A `{id}`-bearing route is not "unownable": the coupled
/// gate resolves it to the deepest CONCRETE ancestor (the literal prefix up to
/// the first wildcard) and requires ownership of that object. So a
/// wildcard-rooted engine verb (`ws/{id}:pageView`,
/// `ws/{id}/pages/{id}/blocks/{id}:cellView`) is authorized against the
/// collection root `ws` — deployable by the operator who owns `ws`, refused for
/// everyone else. Only a LEADING wildcard (`{id}:v`) has no concrete ancestor
/// and is refused outright (SEC-1).
#[tokio::test]
async fn strict_binding_gates_wildcard_routes_on_their_concrete_ancestor() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    // `seed` is the host operator: a root-scope verb is operator-only on an auth host.
    let st = with_reset_policy(auth_state_bound(crate::policy::ObjectBinding::Strict), &["sub:seed"]);
    let seed = mint(r#"{"sub":"seed","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);

    // Before the collection root exists, even its owner-to-be is refused: strict
    // requires the object first. (The adoption cost, and the reason the root must
    // be seed-created before users can reach the host — first PUT wins it.)
    let (s, body) = upload_as(&st, "verb=ws/%7Bid%7D:pageView&kind=action", &seed, &demo).await;
    assert_eq!(s, StatusCode::CONFLICT, "{body}");
    assert!(body.contains("\"restact_code\":\"object-binding\""), "{body}");

    // Seed creates + owns the collection root, then deploys the engine verbs.
    assert_eq!(
        put_json_as(&st, "/v1/ws", &seed, br#"{"kind":"root"}"#).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        upload_as(&st, "verb=ws/%7Bid%7D:pageView&kind=action&exec=public", &seed, &demo)
            .await
            .0,
        StatusCode::CREATED
    );
    assert_eq!(
        upload_as(
            &st,
            "verb=ws/%7Bid%7D/pages/%7Bid%7D/blocks/%7Bid%7D:cellView&kind=action",
            &seed,
            &demo,
        )
        .await
        .0,
        StatusCode::CREATED
    );

    // Bob owns neither `ws` nor anything above it: every wildcard shape is 403,
    // at every depth, because they all resolve to the same concrete ancestor.
    for route in [
        "verb=ws/%7Bid%7D:evilView&kind=action",
        "verb=ws/%7Bid%7D/pages/%7Bid%7D:evilPage&kind=action",
        "verb=ws/%7Bid%7D/pages/%7Bid%7D/blocks/%7Bid%7D:evilCell&kind=action",
    ] {
        let (s, body) = upload_as(&st, route, &bob, &demo).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{route}: {body}");
    }
    // A LEADING wildcard owns no object at all -> refused outright (SEC-1) even for
    // the operator; a non-operator is refused earlier, by the root-scope rule.
    let (s, body) = upload_as(&st, "verb=%7Bid%7D:evil&kind=action", &seed, &demo).await;
    assert_eq!(s, StatusCode::CONFLICT, "{body}");
    assert!(body.contains("\"restact_code\":\"object-binding\""), "{body}");
    let (s, body) = upload_as(&st, "verb=%7Bid%7D:evil&kind=action", &bob, &demo).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{body}");

    // The mechanism is USABLE, not just restrictive: bob creates his own
    // workspace and the seed's wildcard engine verb resolves + runs on it.
    assert_eq!(
        put_json_as(&st, "/v1/ws/bobws", &bob, br#"{"title":"bob"}"#).await,
        StatusCode::NO_CONTENT
    );
    let (s, out) = post_as(&st, "/v1/ws/bobws:pageView", &bob, b"echo hi").await;
    assert_eq!(s, StatusCode::OK, "{out}");
    assert!(out.contains("hi"), "{out}");
    // Bob owns `ws/bobws`, so his own object stays his to extend.
    assert_eq!(
        upload_as(&st, "verb=ws/bobws:mine&kind=action", &bob, &demo)
            .await
            .0,
        StatusCode::CREATED
    );
}

/// The residual `strict` does NOT remove, stated as a test so an adopter cannot
/// miss it: owning a collection ROOT confers verb-definition authority over every
/// entity beneath it (the MOO class/instance model — the collection owner defines
/// the behavior instances inherit). Whoever owns `ws` can inject a verb that
/// resolves on every principal's workspace, so the root must be owned by the
/// operator, never land-grabbable by a user.
#[tokio::test]
async fn strict_binding_root_owner_defines_behavior_for_foreign_entities() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state_bound(crate::policy::ObjectBinding::Strict);
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    // Alice wins the root (first PUT owns it), bob owns only his entity.
    assert_eq!(
        put_json_as(&st, "/v1/ws", &alice, br#"{}"#).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        put_json_as(&st, "/v1/ws/bobws", &bob, br#"{"title":"bob"}"#).await,
        StatusCode::NO_CONTENT
    );
    // Alice's wildcard verb resolves on BOB's object, and runs as its caller.
    assert_eq!(
        upload_as(&st, "verb=ws/%7Bid%7D:classView&kind=action&exec=public", &alice, &demo)
            .await
            .0,
        StatusCode::CREATED
    );
    let (s, out) = post_as(&st, "/v1/ws/bobws:classView", &bob, b"echo hi").await;
    assert_eq!(
        s,
        StatusCode::OK,
        "root ownership defines behavior for every entity beneath: {out}"
    );
    // But she may NOT define a verb on bob's entity directly — the concrete key
    // is gated on the concrete object.
    assert_eq!(
        upload_as(&st, "verb=ws/bobws:direct&kind=action", &alice, &demo)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
}

/// `auto-create` covers the same fresh-key attack for an EXISTING object, and
/// differs only where the object is absent: it mints it caller-owned instead of
/// refusing. So it is the weaker of the two coupled modes for this threat — a
/// squatter reaches any path that is not yet an object — and `strict` is the one
/// to recommend when the application creates its own object graph.
#[tokio::test]
async fn auto_create_binding_gates_a_fresh_key_on_an_existing_foreign_object() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state_bound(crate::policy::ObjectBinding::AutoCreate);
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    assert_eq!(
        put_json_as(&st, "/v1/ws/alicews", &alice, br#"{"title":"alice"}"#).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        upload_as(&st, "verb=ws/alicews:evil&kind=action", &bob, &demo)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    // The absent-object half: bob mints (and owns) the object he deploys on.
    assert_eq!(
        upload_as(&st, "verb=ws/notyet:squat&kind=action", &bob, &demo)
            .await
            .0,
        StatusCode::CREATED
    );
    assert_eq!(
        get_as(&st, "/v1/ws/notyet", &bob).await.0,
        StatusCode::OK,
        "auto-create minted the object it deployed on"
    );
}

/// Compatibility: on an ANONYMOUS-OPEN host the coupled gate is transparent for
/// ownership (every caller is `anonymous`, so every object matches), leaving only
/// strict's existence requirement — the pre-existing ADR-0030 behavior. Nothing
/// about the fresh-key question changes what an anonymous-open deployment sees.
#[tokio::test]
async fn coupled_binding_ownership_is_transparent_when_anonymous_open() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state_bound(crate::policy::ObjectBinding::Strict);
    // One anonymous caller creates the object; another (indistinguishable) one
    // deploys a fresh key on it — no 403 exists to hit.
    assert_eq!(
        send(&st, put_json("/v1/shared", br#"{"k":"v"}"#)).await.0,
        StatusCode::NO_CONTENT
    );
    deploy_demo(&st, "verb=shared:one&kind=action", &demo).await;
    deploy_demo(&st, "verb=shared:two&kind=action", &demo).await;
}

/// M16 — the UNAUTHENTICATED discovery document does not leak owner-sensitive
/// fields: a declared property's `default` value (which may hold a secret) and its
/// read/write ACL tokens are redacted, while the property name + the read-gated
/// `:meta` channel keep full detail.
#[tokio::test]
async fn discovery_redacts_property_defaults_and_acls() {
    let obj = require!(read_artifact(OBJ), "obj_probe.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=conf:probe&kind=action", &obj).await;
    let props = br#"[{"name":"apikey","default":"SECRET-XYZ","acl":{"read":["sub:alice"],"write":["owner"]}}]"#;
    assert_eq!(
        send(&st, put_json("/v1/conf:probe/props", props)).await.0,
        StatusCode::NO_CONTENT
    );

    // Public discovery: the property NAME is advertised but NOT its default/acl.
    let (_, disc) = get(&st, "/.well-known/restact").await;
    assert!(
        disc.contains("apikey"),
        "property name still advertised: {disc}"
    );
    assert!(
        !disc.contains("SECRET-XYZ"),
        "M16: the default value must be redacted: {disc}"
    );
    assert!(
        !disc.contains("sub:alice"),
        "M16: the ACL tokens must be redacted: {disc}"
    );

    // The read-gated `:meta` channel keeps full detail for an authorized reader.
    let (s, meta) = get(&st, "/v1/conf:probe/meta").await;
    assert_eq!(s, StatusCode::OK, "{meta}");
    assert!(
        meta.contains("SECRET-XYZ"),
        "meta keeps the default: {meta}"
    );
    assert!(meta.contains("sub:alice"), "meta keeps the acl: {meta}");
}

/// M5 — the events kill-switch is complete: with `RESTACT_DISABLE_EVENTS` set, a
/// `GET` with `Accept: text/event-stream` is NOT served as an SSE stream — it falls
/// through to the normal data-plane representation (the SSE branch is gated on the
/// SAME flag that suppresses the discovery token + auto-publish).
#[tokio::test]
async fn sse_endpoint_inert_when_events_disabled() {
    // The kill-switch is captured in the AppState flag (M18.4) — no process-global
    // env mutation, so this can't race a parallel SSE test that expects events on.
    let st = fresh_state_no_events();
    let put = send(&st, put_json("/v1/room/1", br#"{"k":"v"}"#)).await.0;
    let req = Request::builder()
        .method("GET")
        .uri("/v1/room/1")
        .header(header::ACCEPT, "text/event-stream")
        .body(Body::empty())
        .unwrap();
    let (s, h, b) = send(&st, req).await;
    assert_eq!(put, StatusCode::NO_CONTENT);
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let ct = h
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        !ct.contains("event-stream"),
        "events disabled → not an SSE stream (ct={ct})"
    );
    assert!(
        String::from_utf8_lossy(&b).contains("\"k\":\"v\""),
        "served the data-plane JSON"
    );
}

/// M18.4 — the SSE endpoint actually DELIVERS retained events and honors
/// `Last-Event-ID` for gap replay. The stream never closes, so read frames from the
/// data stream with a timeout instead of draining the whole body.
#[tokio::test]
async fn sse_delivers_replay_and_honors_last_event_id() {
    let st = fresh_state();
    // The topic object must exist + be readable (the SSE read-gate).
    assert_eq!(
        send(&st, put_json("/v1/room/1", br#"{"k":"v"}"#)).await.0,
        StatusCode::NO_CONTENT
    );
    // Two retained events on the bus (the SSE replay ring).
    let first = st.event_bus.publish("room/1", "enter", "{\"who\":\"a\"}");
    st.event_bus.publish("room/1", "leave", "{\"who\":\"b\"}");

    // Read the SSE data stream until `want_all` are present or it times out.
    async fn read_sse(st: &Arc<AppState>, last_event_id: Option<&str>) -> String {
        let mut b = Request::builder()
            .method("GET")
            .uri("/v1/room/1")
            .header(header::ACCEPT, "text/event-stream");
        if let Some(id) = last_event_id {
            b = b.header("last-event-id", id);
        }
        let resp = router(st)
            .oneshot(b.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let ct = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(ct.contains("text/event-stream"), "ct={ct}");
        let mut stream = resp.into_body().into_data_stream();
        // Gap replay only needs the later event (the earlier one, if wrongly replayed,
        // precedes it); a full replay needs both. Poll to a generous deadline (restact#438).
        let want = if last_event_id.is_some() { "leave" } else { "enter" };
        let mut text = read_until(&mut stream, want).await;
        if last_event_id.is_none() && text.contains("enter") && !text.contains("leave") {
            text.push_str(&read_until(&mut stream, "leave").await);
        }
        text
    }

    // Full replay (after=0) delivers BOTH retained events.
    let all = read_sse(&st, None).await;
    assert!(all.contains("enter"), "replay delivers 'enter': {all:?}");
    assert!(all.contains("leave"), "replay delivers 'leave': {all:?}");

    // Last-Event-ID = the first event's seq replays only events AFTER it ('leave').
    let after_first = read_sse(&st, Some(&first.seq.to_string())).await;
    assert!(
        after_first.contains("leave"),
        "gap replay delivers 'leave': {after_first:?}"
    );
    assert!(
        !after_first.contains("enter"),
        "gap replay skips the acked 'enter': {after_first:?}"
    );
}

/// SSE subscribe is read-ACL gated PER PRINCIPAL and marked uncacheable-by-identity.
/// A topic whose object is not publicly readable answers an anonymous subscriber
/// 404 (indistinguishable from absent — the same no-oracle contract as the
/// data-plane GET), while the owner's authenticated subscribe streams. The stream
/// response carries `Cache-Control: private` + `Vary: Authorization`, so an
/// intermediary can never serve one principal's authenticated stream to another.
/// (Browser `EventSource` cannot send `Authorization`; an authenticated client
/// subscribes with a fetch()-based stream reader — the header contract is what
/// makes that safe through caches.)
#[tokio::test]
async fn sse_subscribe_is_acl_gated_per_principal_and_uncacheable() {
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    // Alice creates a PRIVATE topic object: $policy.read = owner only.
    assert_eq!(
        put_json_as(
            &st,
            "/v1/room/priv",
            &alice,
            br#"{"k":"v","$policy":{"read":["owner"]}}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
    st.event_bus
        .publish("room/priv", "enter", "{\"who\":\"a\"}");

    // Anonymous subscribe → 404, no stream, no existence oracle.
    let anon = Request::builder()
        .method("GET")
        .uri("/v1/room/priv")
        .header(header::ACCEPT, "text/event-stream")
        .body(Body::empty())
        .unwrap();
    let (s, h, _) = send(&st, anon).await;
    assert_eq!(
        s,
        StatusCode::NOT_FOUND,
        "anonymous subscribe to a private topic is not-found"
    );
    let ct = h
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        !ct.contains("event-stream"),
        "no stream for the anonymous caller (ct={ct})"
    );

    // The owner's authenticated subscribe streams — with the cache contract.
    let authed = Request::builder()
        .method("GET")
        .uri("/v1/room/priv")
        .header(header::ACCEPT, "text/event-stream")
        .header(header::AUTHORIZATION, format!("Bearer {alice}"))
        .body(Body::empty())
        .unwrap();
    let resp = router(&st).oneshot(authed).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "the owner subscribes");
    let h = resp.headers();
    let ct = h
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(ct.contains("text/event-stream"), "ct={ct}");
    let cc = h
        .get(header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        cc.contains("private"),
        "Cache-Control marks the stream private: {cc}"
    );
    let vary = h
        .get(header::VARY)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        vary.contains("Authorization"),
        "Vary: Authorization on the stream: {vary}"
    );
}

// =========================================================================
// ADR-0083 half 2 — subtree-scoped event delivery
// =========================================================================

/// Open a `?scope=subtree` (when `subtree`) or plain SSE subscribe on `topic` as
/// `token`, returning the status + a pollable data stream. The request itself
/// resolves almost immediately (it just constructs the `Sse` response); the
/// stream is polled AFTER this returns.
///
/// NOTE on why the test that follows PUBLISHES MANUALLY rather than relying on a
/// real data-plane write's auto-publish: this in-process harness's `AppState`
/// deliberately builds its OWN `event_bus` (`mk_state_bound` above, "this
/// in-process helper just needs a bus to satisfy the struct"), separate from the
/// `WasmtimeExecutor`'s internal bus that a real write's `on_object_write`/
/// `on_object_delete` publish to. In PRODUCTION (`lib.rs`'s `run()`) they are the
/// SAME `Arc` (`let event_bus = wexec.event_bus(); … event_bus,` on `AppState`) —
/// every pre-existing SSE test in this file (`sse_delivers_replay_and_honors_
/// last_event_id`, `sse_subscribe_is_acl_gated_per_principal_and_uncacheable`)
/// already follows this same convention (`st.event_bus.publish(...)` standing in
/// for a real write's auto-publish), and the tests below extend it to
/// `publish_delete`. Real end-to-end (a genuine write auto-publishing over a live
/// SSE connection) is exercised by the black-box conformance suite, not this fast
/// in-process harness. What IS exercised for real here: the object tree + policy
/// state (via genuine `PUT`/`DELETE`, so `state.exec`'s read-gate resolves against
/// real store data) and the full `lib.rs` SSE delivery/gating/id-omission wiring
/// this task adds. The separate, lower-level test
/// `wasm_exec::data::tests::object_delete_threads_the_pre_delete_snapshot_into_the_published_ondelete_event`
/// proves the OTHER half: that a real `object_delete` call captures and threads
/// the correct pre-delete attrs end to end through the SAME executor's own bus.
async fn open_sse(
    state: &Arc<AppState>,
    topic: &str,
    token: &str,
    subtree: bool,
) -> (StatusCode, axum::body::BodyDataStream) {
    let uri = if subtree {
        format!("/v1/{topic}?scope=subtree")
    } else {
        format!("/v1/{topic}")
    };
    let req = Request::builder()
        .method("GET")
        .uri(uri)
        .header(header::ACCEPT, "text/event-stream")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let resp = router(state).oneshot(req).await.unwrap();
    let status = resp.status();
    (status, resp.into_body().into_data_stream())
}

/// Generous bound for a positive SSE wait: a loaded runner may take seconds to deliver a
/// frame, and the poll returns the moment the frame arrives, so the bound costs nothing
/// when healthy (restact#438).
const SSE_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Poll `stream` until its accumulated text contains `want`. Returns as soon as it does;
/// gives up only at `SSE_WAIT` (or end of stream), never on a short idle gap.
async fn read_until(stream: &mut axum::body::BodyDataStream, want: &str) -> String {
    use tokio_stream::StreamExt;
    let deadline = tokio::time::Instant::now() + SSE_WAIT;
    let mut text = String::new();
    while !text.contains(want) {
        match tokio::time::timeout_at(deadline, stream.next()).await {
            Ok(Some(Ok(chunk))) => text.push_str(&String::from_utf8_lossy(&chunk)),
            _ => break,
        }
    }
    text
}

/// The suppression check: `absent` was published BEFORE this call and must not reach
/// `stream`. Publishes a `sentinel` frame on `topic` (a topic the subscriber may read),
/// reads until the sentinel arrives, then drains until the stream is Pending, and returns
/// everything seen. The exact-topic and subtree channels are merged with a round-robin
/// `select`, so the sentinel (exact-topic channel) arriving proves nothing about the
/// subtree arm; the drain polls both arms to Pending (in-process publish fans out
/// synchronously, so Pending means both are empty). Asserting the sentinel arrived makes
/// the check fail loudly if the stream machinery is not live.
async fn read_through_sentinel(
    st: &Arc<AppState>,
    stream: &mut axum::body::BodyDataStream,
    topic: &str,
) -> String {
    const SENTINEL: &str = "SENTINEL-438-DONE";
    st.event_bus.publish(topic, "sentinel", &format!(r#"{{"tag":"{SENTINEL}"}}"#));
    let text = read_until(stream, SENTINEL).await;
    assert!(text.contains(SENTINEL), "the sentinel frame must arrive (the stream is live): {text:?}");
    text + &sse_drain(stream, 200).await
}

/// Test intent 1 (inherited case, admit) + the base "descendant write reaches a
/// subtree subscriber" mechanism: a policy-less child under a marked, inherited
/// anchor is written; an opted-in subscriber the ANCHOR admits receives the
/// `onChange`, addressed by the payload's `object` field, carrying NO `id:` line
/// (the id-omission MUST — a subtree frame must never move the reconnect cursor).
#[tokio::test]
async fn subtree_delivery_inherited_case_admits_a_reader_the_anchor_allows() {
    let st = auth_state_inherit();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    assert_eq!(
        put_json_as(
            &st,
            "/v1/ws1",
            &alice,
            br#"{"$policy":{"inherit":true,"read":["owner","sub:bob"],"write":["owner","sub:bob"],"delete":["owner"]}}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
    // A policy-less child — real write, so `state.exec`'s read-gate resolves it
    // against the real store (bob is admitted via the anchor).
    assert_eq!(
        put_json_as(&st, "/v1/ws1/pages/p1", &alice, br#"{"body":"hi"}"#).await,
        StatusCode::NO_CONTENT
    );
    let (status, mut stream) = open_sse(&st, "ws1", &bob, true).await;
    assert_eq!(status, StatusCode::OK);
    st.event_bus.publish(
        "ws1/pages/p1",
        "onChange",
        r#"{"event":"onChange","object":"ws1/pages/p1","subject":"alice"}"#,
    );
    let text = read_until(&mut stream, "ws1/pages/p1").await;
    assert!(text.contains("onChange"), "delivers onChange: {text:?}");
    assert!(
        text.contains("\"object\":\"ws1/pages/p1\""),
        "the descendant path in the payload's object field: {text:?}"
    );
    assert!(
        !text.contains("\nid:") && !text.starts_with("id:"),
        "subtree-delivered frames MUST omit the id: line: {text:?}"
    );
}

/// Test intent 2 (inherited case, suppress): the SAME shape, but a subscriber the
/// anchor's policy DENIES receives nothing for that commit — the per-delivery
/// read-gate applied to the written descendant path.
#[tokio::test]
async fn subtree_delivery_inherited_case_suppresses_a_reader_the_anchor_denies() {
    let st = auth_state_inherit();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let carol = mint(r#"{"sub":"carol","exp":9999999999}"#); // never admitted
                                                              // Carol cannot even subscribe to a private anchor (the pre-existing subscribe-
                                                              // time read-ACL gate) — so exercise suppression on a topic she CAN subscribe to
                                                              // but whose descendant she cannot read: a PUBLIC anchor whose child is governed
                                                              // by a DIFFERENT, tighter marked anchor nested underneath.
    assert_eq!(
        put_json_as(
            &st,
            "/v1/pub",
            &alice,
            br#"{"$policy":{"inherit":true,"read":["public"],"write":["owner"],"delete":["owner"]}}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        put_json_as(
            &st,
            "/v1/pub/secret",
            &alice,
            br#"{"$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        put_json_as(&st, "/v1/pub/secret/child", &alice, br#"{"body":"private"}"#).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        get_as(&st, "/v1/pub/secret/child", &carol).await.0,
        StatusCode::NOT_FOUND,
        "sanity: carol truly cannot read the descendant"
    );
    let (status, mut stream) = open_sse(&st, "pub", &carol, true).await;
    assert_eq!(status, StatusCode::OK, "pub is publicly subscribable");
    st.event_bus.publish(
        "pub/secret/child",
        "onChange",
        r#"{"event":"onChange","object":"pub/secret/child","subject":"alice"}"#,
    );
    let text = read_through_sentinel(&st, &mut stream, "pub").await;
    assert!(
        !text.contains("pub/secret/child"),
        "carol may not read pub/secret (own tighter policy) — the write must be suppressed: {text:?}"
    );
}

/// Test intent 3 (explicit-own-policy, preserve — "the ghost case"): a child
/// carrying its OWN `$policy` (admitting bob where the workspace has no anchor at
/// all) is deleted. Bob's opted-in connection still receives the `onDelete` — the
/// pre-delete read-gate pin means the gate a delivery gets is the gate a `GET` at
/// T−ε would have gotten, so a subscriber the object admitted YESTERDAY is not
/// ghosted by its own removal. The pre-delete snapshot is exactly what a real
/// `object_delete` would have captured (own `$policy` + `$owner`), constructed by
/// hand here only because this harness's bus can't observe the real capture — see
/// `open_sse`'s doc, and the separate real end-to-end proof named there.
#[tokio::test]
async fn subtree_delivery_explicit_own_policy_preserves_the_yesterday_readable_subscribers_ondelete() {
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    assert_eq!(
        put_json_as(&st, "/v1/ws3", &alice, br#"{"title":"root"}"#).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        put_json_as(
            &st,
            "/v1/ws3/note",
            &alice,
            br#"{"body":"hi","$policy":{"read":["owner","sub:bob"],"write":["owner"],"delete":["owner"]}}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
    // Sanity: bob really could read it before deletion (the object's OWN policy).
    assert_eq!(get_as(&st, "/v1/ws3/note", &bob).await.0, StatusCode::OK);
    let (status, mut stream) = open_sse(&st, "ws3", &bob, true).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(delete_as(&st, "/v1/ws3/note", &alice).await, StatusCode::NO_CONTENT);
    // The delete succeeded for real (proven above); simulate its auto-publish with
    // the pre-delete snapshot the real object_delete would have captured.
    let mut pre_attrs = std::collections::BTreeMap::new();
    pre_attrs.insert(
        "$policy".to_string(),
        r#"{"read":["owner","sub:bob"],"write":["owner"],"delete":["owner"]}"#.to_string(),
    );
    pre_attrs.insert("$owner".to_string(), "alice".to_string());
    st.event_bus.publish_delete(
        "ws3/note",
        "onDelete",
        r#"{"event":"onDelete","object":"ws3/note","subject":"alice"}"#,
        Arc::new(pre_attrs),
    );
    let text = read_until(&mut stream, "onDelete").await;
    assert!(text.contains("onDelete"), "bob still gets the onDelete: {text:?}");
    assert!(text.contains("\"object\":\"ws3/note\""), "{text:?}");
}

/// Test intent 4 (explicit-own-policy, no-leak — "the disclosure case"): a child
/// carrying its OWN `$policy` TIGHTER than its anchor (denies carol; the anchor
/// alone would admit her) is deleted. Carol's opted-in connection receives
/// NOTHING — the pre-delete snapshot's OWN `$policy` wins over the anchor
/// (exactly as a live read always would have), so deletion is not the one
/// operation that discloses what the object's whole life concealed.
#[tokio::test]
async fn subtree_delivery_explicit_own_policy_never_leaks_a_delete_to_a_principal_it_always_denied() {
    let st = auth_state_inherit();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let carol = mint(r#"{"sub":"carol","exp":9999999999}"#);
    assert_eq!(
        put_json_as(
            &st,
            "/v1/ws4",
            &alice,
            br#"{"$policy":{"inherit":true,"read":["public"],"write":["owner"],"delete":["owner"]}}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        put_json_as(
            &st,
            "/v1/ws4/secret",
            &alice,
            br#"{"body":"shh","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
    // Sanity: carol really could NOT read it before deletion (own policy beats the anchor).
    assert_eq!(get_as(&st, "/v1/ws4/secret", &carol).await.0, StatusCode::NOT_FOUND);
    let (status, mut stream) = open_sse(&st, "ws4", &carol, true).await;
    assert_eq!(status, StatusCode::OK, "ws4 itself is publicly subscribable");
    assert_eq!(delete_as(&st, "/v1/ws4/secret", &alice).await, StatusCode::NO_CONTENT);
    let mut pre_attrs = std::collections::BTreeMap::new();
    pre_attrs.insert(
        "$policy".to_string(),
        r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#.to_string(),
    );
    pre_attrs.insert("$owner".to_string(), "alice".to_string());
    st.event_bus.publish_delete(
        "ws4/secret",
        "onDelete",
        r#"{"event":"onDelete","object":"ws4/secret","subject":"alice"}"#,
        Arc::new(pre_attrs),
    );
    let text = read_through_sentinel(&st, &mut stream, "ws4").await;
    assert!(
        !text.contains("ws4/secret"),
        "carol never had read authority on the secret — its deletion must not leak to her: {text:?}"
    );
}

/// Test intent 6 (non-opted-in byte-identity): a plain subscribe (no
/// `?scope=subtree`) sees ONLY its own topic's events — a descendant write must
/// never appear on it, exactly as before this feature existed.
#[tokio::test]
async fn non_opted_in_subscriber_stays_byte_identical_and_never_sees_descendant_writes() {
    let st = auth_state_inherit();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    assert_eq!(
        put_json_as(
            &st,
            "/v1/ws5",
            &alice,
            br#"{"$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
    let (status, mut stream) = open_sse(&st, "ws5", &alice, /* subtree = */ false).await;
    assert_eq!(status, StatusCode::OK);
    st.event_bus.publish(
        "ws5/pages/p1",
        "onChange",
        r#"{"event":"onChange","object":"ws5/pages/p1","subject":"alice"}"#,
    );
    let text = read_through_sentinel(&st, &mut stream, "ws5").await;
    assert!(
        !text.contains("ws5/pages/p1"),
        "a non-opted-in subscriber must never see a descendant write: {text:?}"
    );
}

/// Double opt-in (backward compatibility): a `?scope=<anything other than
/// "subtree">` (or a typo) behaves exactly like no scope at all, never
/// partially-subtree.
#[tokio::test]
async fn an_unrecognized_scope_value_behaves_exactly_like_no_scope() {
    let st = auth_state_inherit();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    assert_eq!(
        put_json_as(
            &st,
            "/v1/ws6",
            &alice,
            br#"{"$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
    let req = Request::builder()
        .method("GET")
        .uri("/v1/ws6?scope=bogus")
        .header(header::ACCEPT, "text/event-stream")
        .header(header::AUTHORIZATION, format!("Bearer {alice}"))
        .body(Body::empty())
        .unwrap();
    let resp = router(&st).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let mut stream = resp.into_body().into_data_stream();
    st.event_bus.publish(
        "ws6/pages/p1",
        "onChange",
        r#"{"event":"onChange","object":"ws6/pages/p1","subject":"alice"}"#,
    );
    let text = read_through_sentinel(&st, &mut stream, "ws6").await;
    assert!(
        !text.contains("ws6/pages/p1"),
        "an unrecognized scope value must not opt into subtree delivery: {text:?}"
    );
}

/// The `targeted-invalidation` discovery token is advertised once events are
/// enabled (both halves are now implemented; the token is gated on the SAME
/// switch as `event-subscriptions`/`verb-subscriptions` — the raw
/// `RESTACT_DISABLE_EVENTS` env var, per `discovery.rs`'s existing, unchanged
/// pattern). NOTE: the "withheld when disabled" half of this gate is NOT
/// separately re-tested here — `discovery.rs`'s events block reads the process
/// env var directly (not `AppState.events_enabled`, the M18.4 in-memory flag
/// `fresh_state_no_events` sets specifically so SSE-endpoint tests don't race a
/// real env mutation), a pre-existing asymmetry this task did not introduce and
/// does not change; `event-subscriptions`/`verb-subscriptions` were never
/// exercised for their "off" case via this harness either.
#[tokio::test]
async fn targeted_invalidation_token_is_advertised_when_events_are_enabled() {
    let st = fresh_state();
    let (_s, _h, b) = send(
        &st,
        Request::builder()
            .method("GET")
            .uri("/.well-known/restact")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let doc: serde_json::Value = serde_json::from_str(&String::from_utf8_lossy(&b)).unwrap();
    let feats: Vec<&str> = doc["service"]["features"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(
        feats.contains(&"targeted-invalidation"),
        "features: {feats:?}"
    );
    assert!(
        feats.contains(&"event-subscriptions"),
        "sanity: advertised alongside the SAME switch it rides: {feats:?}"
    );
}

/// M3 — async-operation ids are unguessable (a random suffix beyond the sequential
/// counter) and owner-scoped, so one caller can't poll another's work by guessing
/// `op-N`.
#[tokio::test]
async fn async_op_id_is_unguessable_and_owner_scoped() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    deploy_demo_as(&st, "verb=demo:run", &alice, &demo).await;

    let req = Request::builder()
        .method("POST")
        .uri("/v1/demo:run")
        .header("prefer", "respond-async")
        .header(header::AUTHORIZATION, format!("Bearer {alice}"))
        .body(Body::from(&b"echo hi"[..]))
        .unwrap();
    let (s, _, b) = send(&st, req).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{}", String::from_utf8_lossy(&b));
    let v: serde_json::Value = serde_json::from_str(&String::from_utf8_lossy(&b)).unwrap();
    let id = v["callId"].as_str().unwrap();
    // op-<counter>-<~22-char random base64> — carries an unguessable suffix.
    assert!(id.starts_with("op-"), "id: {id}");
    assert!(
        id.len() >= "op-0-".len() + 16,
        "id must carry a random suffix: {id}"
    );

    // A DIFFERENT principal cannot poll alice's operation (owner-scoped 404).
    assert_eq!(
        get_as(&st, &format!("/operations/{id}"), &bob).await.0,
        StatusCode::NOT_FOUND
    );
    // alice can.
    assert_eq!(
        get_as(&st, &format!("/operations/{id}"), &alice).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn async_operation_lifecycle_and_cancel() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=demo:run", &demo).await;

    // Prefer: respond-async → 202 + Location.
    let req = Request::builder()
        .method("POST")
        .uri("/v1/demo:run")
        .header("prefer", "respond-async")
        .body(Body::from(&b"echo polled"[..]))
        .unwrap();
    let (s, h, b) = send(&st, req).await;
    assert_eq!(s, StatusCode::ACCEPTED);
    let loc = h
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(v["statusUrl"].as_str().unwrap(), loc);

    // Poll until done.
    let mut done_body = String::new();
    for _ in 0..100 {
        let (s, body) = get(&st, &loc).await;
        assert_eq!(s, StatusCode::OK);
        if body.contains("\"done\":true") {
            done_body = body;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        done_body.contains("polled"),
        "operation result: {done_body}"
    );

    // Unknown operation → 404.
    let (s, _) = get(&st, "/operations/op-nope").await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // Cancel a long-running operation.
    let req = Request::builder()
        .method("POST")
        .uri("/v1/demo:run")
        .header("prefer", "respond-async")
        .body(Body::from(&b"loop"[..]))
        .unwrap();
    let (_, h, _) = send(&st, req).await;
    let cloc = h
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let (s, body) = send_method(&st, "DELETE", &cloc).await;
    assert_eq!(s, StatusCode::OK);
    assert!(body.contains("cancel"), "{body}");
    // Cancelling an unknown operation → 404.
    let (s, _) = send_method(&st, "DELETE", "/operations/op-nope").await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

// =========================================================================
// Object data plane (the noun)
// =========================================================================

#[tokio::test]
async fn data_plane_put_get_and_validation() {
    let st = fresh_state();
    // PUT object data → 204; GET → JSON.
    let (s, _, _) = send(
        &st,
        put_json("/v1/things/1", br##"{"document":"# Title\n\nbody"}"##),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, b) = get(&st, "/v1/things/1").await;
    assert_eq!(s, StatusCode::OK);
    assert!(b.contains("document") && b.contains("body"), "{b}");

    // Validation: non-string value, non-object body, reserved $ field → 400.
    let (s, _, _) = send(&st, put_json("/v1/things/2", br#"{"document":123}"#)).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _, _) = send(&st, put_json("/v1/things/3", br#""nope""#)).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    // A reserved system field (other than the writable `$policy`/`$owner`) → 400.
    let (s, _, _) = send(&st, put_json("/v1/things/1", br#"{"$created":"now"}"#)).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // GET an object with no data → 404; POST a bare path → 405.
    let (s, _) = get(&st, "/v1/things/missing").await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = post(&st, "/v1/nocolon", b"x").await;
    assert_eq!(s, StatusCode::METHOD_NOT_ALLOWED);

    // OPTIONS on a bare object advertises GET/PUT.
    let (s, h, _) = send(
        &st,
        Request::builder()
            .method("OPTIONS")
            .uri("/v1/things/1")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert!(h
        .get(header::ALLOW)
        .unwrap()
        .to_str()
        .unwrap()
        .contains("PUT"));

    // The reserved @ namespace is not client-addressable → 400.
    let (s, _, _) = send(&st, put_json("/v1/@shared/x", br#"{"x":"pwn"}"#)).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = get(&st, "/v1/@shared/x").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn object_listing_lists_readable_objects_sorted() {
    let st = fresh_state();
    // The endpoint is always present; an empty store lists nothing.
    let (s, b) = get(&st, "/v1").await;
    assert_eq!(s, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&b).unwrap();
    assert_eq!(v["objects"].as_array().unwrap().len(), 0, "{b}");

    // Two objects written through the data plane.
    send(
        &st,
        put_json("/v1/counters/1", br#"{"count":"1","title":"hi"}"#),
    )
    .await;
    send(&st, put_json("/v1/docs/intro", br#"{"body":"hello"}"#)).await;

    let (s, b) = get(&st, "/v1").await;
    assert_eq!(s, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&b).unwrap();
    let objs = v["objects"].as_array().unwrap();
    // Sorted by path (object_paths is sorted).
    let paths: Vec<&str> = objs.iter().map(|o| o["path"].as_str().unwrap()).collect();
    assert_eq!(paths, vec!["counters/1", "docs/intro"], "{b}");
    // `properties` counts caller-readable keys — `$owner` is reserved/excluded.
    assert_eq!(objs[0]["properties"].as_u64().unwrap(), 2, "{b}");
    assert_eq!(objs[1]["properties"].as_u64().unwrap(), 1, "{b}");
}

#[tokio::test]
async fn object_listing_acl_filters_and_counts_under_auth() {
    // The "listing ⊆ readable" invariant under a real principal (review T-F1/T-F2):
    // an object none of whose properties the caller may read is OMITTED, and the
    // `properties` count reflects only the caller-readable subset (no count leak).
    let obj = require!(read_artifact(OBJ), "obj_probe.wasm");
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);

    // A verb on vault/{id} declaring a public-read prop and an alice-only-read prop
    // (both publicly writable, so alice can seed the data). Deployed + declared by
    // alice — anonymous may not manage verbs when auth is on (M3).
    deploy_demo_as(&st, "verb=vault/{id}:probe&kind=action", &alice, &obj).await;
    let s = put_json_as(
        &st,
        "/v1/vault/{id}:probe/props",
        &alice,
        br#"[{"name":"pub","acl":{"read":["public"],"write":["public"]}},{"name":"sec","acl":{"read":["sub:alice"],"write":["public"]}}]"#,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);

    // vault/1 has both props; vault/2 has ONLY the alice-only prop.
    assert_eq!(
        put_json_as(&st, "/v1/vault/1", &alice, br#"{"pub":"p","sec":"s"}"#).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        put_json_as(&st, "/v1/vault/2", &alice, br#"{"sec":"s"}"#).await,
        StatusCode::NO_CONTENT
    );

    // Count the `properties` reported for `path` in a `GET /v1` body, or None if absent.
    let count = |body: &str, path: &str| -> Option<u64> {
        let v: serde_json::Value = serde_json::from_str(body).unwrap();
        v["objects"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["path"] == path)
            .map(|o| o["properties"].as_u64().unwrap())
    };

    // Alice sees both objects; vault/1 → 2 (pub+sec), vault/2 → 1 (sec).
    let (s, la) = get_as(&st, "/v1", &alice).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(count(&la, "vault/1"), Some(2), "{la}");
    assert_eq!(count(&la, "vault/2"), Some(1), "{la}");

    // Bob: vault/1 shows ONLY the public prop (count 1, `sec` not leaked); vault/2
    // (all-unreadable to bob) is OMITTED entirely — the T-F1 invariant.
    let (s, lb) = get_as(&st, "/v1", &bob).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        count(&lb, "vault/1"),
        Some(1),
        "bob must not see sec's count: {lb}"
    );
    assert_eq!(
        count(&lb, "vault/2"),
        None,
        "vault/2 must be hidden from bob: {lb}"
    );
}

#[tokio::test]
async fn prop_matcher_per_instance_acl() {
    // ADR-0042: `prop:<name>` admits the subject named by THIS instance's value
    // for `<name>` — the "truly private mail" case: each letter's `body` is
    // host-hidden from everyone but its own addressee (+ the owner), with one
    // declaration on the collection.
    let obj = require!(read_artifact(OBJ), "obj_probe.wasm");
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    let carol = mint(r#"{"sub":"carol","exp":9999999999}"#);

    // Alice declares on mail/{id}: `for` (public addressee label) and `body`
    // readable only by [prop:for, owner]. Publicly writable so anyone can send.
    deploy_demo_as(&st, "verb=mail/{id}:probe&kind=action", &alice, &obj).await;
    let s = put_json_as(
        &st,
        "/v1/mail/{id}:probe/props",
        &alice,
        br#"[{"name":"for","acl":{"read":["public"],"write":["public"]}},{"name":"body","acl":{"read":["prop:for","owner"],"write":["public"]}}]"#,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);

    // Two letters: mail/1 for bob, mail/2 for carol.
    assert_eq!(
        put_json_as(
            &st,
            "/v1/mail/1",
            &alice,
            br#"{"for":"bob","body":"meet at dawn"}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        put_json_as(
            &st,
            "/v1/mail/2",
            &alice,
            br#"{"for":"carol","body":"the cake is ready"}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );

    // Each addressee reads exactly their own letter's body; the matcher resolves
    // PER INSTANCE (the same declaration admits different subjects per object).
    let (s, b) = get_as(&st, "/v1/mail/1", &bob).await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        b.contains("meet at dawn"),
        "addressee reads their letter: {b}"
    );
    let (_, b) = get_as(&st, "/v1/mail/2", &bob).await;
    assert!(!b.contains("cake"), "bob must not read carol's letter: {b}");
    let (_, b) = get_as(&st, "/v1/mail/2", &carol).await;
    assert!(b.contains("the cake is ready"), "carol reads hers: {b}");
    // The owner matcher still composes (OR-list).
    let (_, b) = get_as(&st, "/v1/mail/1", &alice).await;
    assert!(
        b.contains("meet at dawn"),
        "owner reads via the owner matcher: {b}"
    );
    // Anonymous: the `for` label is public, the body is not.
    let (_, b) = get(&st, "/v1/mail/1").await;
    assert!(
        b.contains("bob") && !b.contains("meet at dawn"),
        "anon sees label only: {b}"
    );

    // The documented LISTING residual closes: a `read_mask` projection can no
    // longer surface a value the bare GET would withhold (it goes through the
    // same ACL-filtered read).
    let (s, lb) = get_as(&st, "/v1?read_mask=body", &carol).await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        !lb.contains("meet at dawn"),
        "listing must not leak bob's body to carol: {lb}"
    );
    assert!(
        lb.contains("the cake is ready"),
        "carol's own letter projects: {lb}"
    );

    // `prop:` in a VERB policy is rejected (400): no instance exists to resolve it.
    let s = put_json_as(
        &st,
        "/v1/mail/{id}:probe/policy",
        &alice,
        br#"{"execute":["prop:for"]}"#,
    )
    .await;
    assert_eq!(
        s,
        StatusCode::BAD_REQUEST,
        "prop: must be invalid in verb policy"
    );

    // `prop:` in object `$policy`: the WHOLE object readable only by addressee/owner.
    assert_eq!(
        put_json_as(
            &st,
            "/v1/mail/3",
            &alice,
            br#"{"for":"bob","body":"s","$policy":{"read":["prop:for","owner"]}}"#,
        )
        .await,
        StatusCode::NO_CONTENT
    );
    let (s, _) = get_as(&st, "/v1/mail/3", &bob).await;
    assert_eq!(s, StatusCode::OK, "addressee passes the $policy.read gate");
    let (s, _) = get_as(&st, "/v1/mail/3", &carol).await;
    assert_eq!(
        s,
        StatusCode::NOT_FOUND,
        "non-addressee: absent-indistinguishable 404"
    );
}

#[tokio::test]
async fn object_policy_read_back_gated_by_manage_authority() {
    // `$policy` is write-only in the representation; the `?meta=policy` channel
    // (ADR-0031, feature object-policy-read) reads it back, gated on MANAGE
    // authority (the object's `write` policy) — owner + delegated managers may read
    // it; everyone else, and a missing object, get 404 (no oracle). The plain
    // representation never carries `$policy`.
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    let carol = mint(r#"{"sub":"carol","exp":9999999999}"#);

    // Alice owns widgets/1 and delegates manage authority to bob via `write`.
    assert_eq!(
        put_json_as(
            &st,
            "/v1/widgets/1",
            &alice,
            br#"{"color":"teal","$policy":{"read":["public"],"write":["owner","sub:bob"],"delete":["owner"]}}"#,
        )
        .await,
        StatusCode::NO_CONTENT,
    );

    // Owner reads it back: 200, echoes $owner + the effective tokens (incl. delegate).
    let (s, body) = get_as(&st, "/v1/widgets/1?meta=policy", &alice).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert!(body.contains("\"owner\":\"alice\""), "owner echoed: {body}");
    assert!(body.contains("sub:bob"), "delegate token present: {body}");
    assert!(
        body.contains("\"delete\":[\"owner\"]"),
        "effective delete: {body}"
    );

    // Delegated manager (in the write set) may also read it.
    let (s, _) = get_as(&st, "/v1/widgets/1?meta=policy", &bob).await;
    assert_eq!(s, StatusCode::OK);

    // A non-manager principal, and an anonymous caller, get 404 (absent-indistinguishable).
    assert_eq!(
        get_as(&st, "/v1/widgets/1?meta=policy", &carol).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(&st, "/v1/widgets/1?meta=policy").await.0,
        StatusCode::NOT_FOUND
    );

    // Unknown facet → 400; missing object → 404.
    assert_eq!(
        get_as(&st, "/v1/widgets/1?meta=bogus", &alice).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        get_as(&st, "/v1/widgets/absent?meta=policy", &alice)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    // The reserved `@`-namespace is not a client-addressable object → 400 (parity
    // with the data plane; the `?meta=policy` channel must not read internal keys).
    assert_eq!(
        get_as(&st, "/v1/@shared/x?meta=policy", &alice).await.0,
        StatusCode::BAD_REQUEST
    );

    // The plain representation still omits `$policy` (and the public read works).
    let (s, rep) = get_as(&st, "/v1/widgets/1", &carol).await;
    assert_eq!(s, StatusCode::OK);
    assert!(rep.contains("teal"), "public read of body: {rep}");
    assert!(
        !rep.contains("$policy"),
        "$policy must not leak into the representation: {rep}"
    );
}

#[tokio::test]
async fn object_ownership_is_fixed() {
    // ADR-0111 D1 (supersedes ADR-0034's transfer): `$owner` is fixed at creation. A
    // write-manager may not seize it, the owner may not give it away, and the owner may
    // restate it (a no-op).
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    let carol = mint(r#"{"sub":"carol","exp":9999999999}"#);

    // alice creates the object (first-writer-owns) and delegates WRITE to bob.
    assert_eq!(
        put_json_as(
            &st,
            "/v1/proj",
            &alice,
            br#"{"k":"v","$policy":{"write":["owner","sub:bob"]}}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
    // bob is a write-manager but NOT the owner; carol has no authority.
    assert_eq!(
        put_json_as(&st, "/v1/proj", &bob, br#"{"$owner":"bob"}"#).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        put_json_as(&st, "/v1/proj", &carol, br#"{"$owner":"carol"}"#).await,
        StatusCode::FORBIDDEN
    );
    // An empty subject is a malformed value -> 400 (caught at input validation).
    assert_eq!(
        put_json_as(&st, "/v1/proj", &alice, br#"{"$owner":""}"#).await,
        StatusCode::BAD_REQUEST
    );

    // The owner cannot give ownership away.
    assert_eq!(
        put_json_as(&st, "/v1/proj", &alice, br#"{"$owner":"carol"}"#).await,
        StatusCode::FORBIDDEN
    );
    // Restating the current owner is a no-op.
    assert_eq!(
        put_json_as(&st, "/v1/proj", &alice, br#"{"$owner":"alice"}"#).await,
        StatusCode::NO_CONTENT
    );

    // The owner read-back is unchanged.
    let (s, body) = get_as(&st, "/v1/proj?meta=policy", &alice).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert!(
        body.contains("\"owner\":\"alice\""),
        "owner is still alice: {body}"
    );
}

#[tokio::test]
async fn object_policy_raw_vs_effective_read() {
    // ADR-0034: `?meta=policy` returns the EFFECTIVE policy (defaults filled);
    // `?meta=policy&raw=1` returns only the dimensions the owner explicitly set, so
    // a manager can tell a default-by-omission from an explicit default.
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    // Set ONLY the read dimension; write/delete left to default (owner).
    assert_eq!(
        put_json_as(
            &st,
            "/v1/cfg",
            &alice,
            br#"{"k":"v","$policy":{"read":["role:viewer"]}}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
    // Effective: read set + write/delete defaults filled.
    let (s, eff) = get_as(&st, "/v1/cfg?meta=policy", &alice).await;
    assert_eq!(s, StatusCode::OK);
    assert!(eff.contains("role:viewer"), "effective read: {eff}");
    assert!(
        eff.contains("\"write\":[\"owner\"]") && eff.contains("\"delete\":[\"owner\"]"),
        "effective fills defaults: {eff}"
    );
    // Raw: only the explicitly-set dimension; unset ones are empty.
    let (s, raw) = get_as(&st, "/v1/cfg?meta=policy&raw=1", &alice).await;
    assert_eq!(s, StatusCode::OK);
    assert!(raw.contains("role:viewer"), "raw read: {raw}");
    assert!(
        raw.contains("\"write\":[]") && raw.contains("\"delete\":[]"),
        "raw shows unset dimensions empty (default-by-omission): {raw}"
    );
}

// ---- Prefix-inherited object policy over HTTP (ADR-0062) -------------------

#[tokio::test]
async fn policy_inheritance_discovery_and_meta_source_gated_by_flag() {
    // Flag OFF: the `object-policy-inheritance` feature token is absent and
    // `?meta=policy` carries no `source` field (byte-identical to pre-ADR-0062).
    let off = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let (_, disc_off) = get(&off, "/.well-known/restact").await;
    assert!(
        !disc_off.contains("object-policy-inheritance"),
        "feature token must be ABSENT when the flag is off: {disc_off}"
    );
    assert_eq!(
        put_json_as(&off, "/v1/ws/1", &alice, br#"{"body":"x"}"#).await,
        StatusCode::NO_CONTENT
    );
    let (_, meta_off) = get_as(&off, "/v1/ws/1?meta=policy", &alice).await;
    assert!(
        !meta_off.contains("\"source\""),
        "no source field when the flag is off: {meta_off}"
    );

    // Flag ON: the token is advertised and `source` reports governance.
    let on = auth_state_inherit();
    let (_, disc_on) = get(&on, "/.well-known/restact").await;
    assert!(
        disc_on.contains("object-policy-inheritance"),
        "feature token advertised when enabled: {disc_on}"
    );
    // A plain object (no anchor) reports source "self" (it set its own $policy) or
    // "default". Here alice sets an own $policy → "self".
    assert_eq!(
        put_json_as(
            &on,
            "/v1/plain/1",
            &alice,
            br#"{"body":"x","$policy":{"read":["public"]}}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
    let (_, meta_self) = get_as(&on, "/v1/plain/1?meta=policy", &alice).await;
    assert!(meta_self.contains("\"source\":\"self\""), "self source: {meta_self}");
}

#[tokio::test]
async fn policy_inheritance_end_to_end_grant_matrix() {
    // The M8 core matrix over the real router + HS256 auth: one marked anchor on a
    // workspace root governs the whole tree; a policy-less child is private to the
    // owner, an admitted editor may read/create, a stranger is 404 everywhere.
    let st = auth_state_inherit();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    let carol = mint(r#"{"sub":"carol","exp":9999999999}"#);

    // Alice creates a private, marked workspace root (owner + editor bob).
    assert_eq!(
        put_json_as(
            &st,
            "/v1/ws",
            &alice,
            br#"{"$policy":{"inherit":true,"read":["owner","sub:bob"],"write":["owner","sub:bob"],"delete":["owner"]}}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );

    // Alice writes a policy-less child under the root.
    assert_eq!(
        put_json_as(&st, "/v1/ws/pages/p1", &alice, br#"{"body":"secret"}"#).await,
        StatusCode::NO_CONTENT
    );

    // Reads: owner 200; editor bob 200; stranger carol + anonymous 404
    // (absent-indistinguishable — the child has NO own policy, it inherits).
    assert_eq!(get_as(&st, "/v1/ws/pages/p1", &alice).await.0, StatusCode::OK);
    assert_eq!(get_as(&st, "/v1/ws/pages/p1", &bob).await.0, StatusCode::OK);
    assert_eq!(get_as(&st, "/v1/ws/pages/p1", &carol).await.0, StatusCode::NOT_FOUND);
    assert_eq!(get(&st, "/v1/ws/pages/p1").await.0, StatusCode::NOT_FOUND);

    // `?meta=policy` reports the governing anchor as the source.
    let (s, meta) = get_as(&st, "/v1/ws/pages/p1?meta=policy", &alice).await;
    assert_eq!(s, StatusCode::OK, "{meta}");
    assert!(meta.contains("\"source\":\"ws\""), "source is the anchor path: {meta}");

    // Creation gate: stranger carol cannot first-write under the governed tree
    // (404 — she also cannot read it). Editor bob can, and owns his new object.
    assert_eq!(
        put_json_as(&st, "/v1/ws/pages/p2", &carol, br#"{"body":"sneak"}"#).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        put_json_as(&st, "/v1/ws/pages/p2", &bob, br#"{"body":"legit"}"#).await,
        StatusCode::NO_CONTENT
    );
    // bob's block is still governed by alice's anchor: carol still can't read it.
    assert_eq!(get_as(&st, "/v1/ws/pages/p2", &carol).await.0, StatusCode::NOT_FOUND);

    // Manage-tightening: editor bob cannot un-private his own block by writing its
    // $policy (that is a MANAGE act — anchor owner only).
    assert_eq!(
        put_json_as(
            &st,
            "/v1/ws/pages/p2",
            &bob,
            br#"{"$policy":{"read":["public"]}}"#
        )
        .await,
        StatusCode::FORBIDDEN
    );

    // Revoke (α, full governance): alice removes bob from the root policy; bob loses
    // access to EVERYTHING under it, including the block he authored.
    assert_eq!(
        put_json_as(
            &st,
            "/v1/ws",
            &alice,
            br#"{"$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        get_as(&st, "/v1/ws/pages/p2", &bob).await.0,
        StatusCode::NOT_FOUND,
        "revoke means revoke — bob loses access to his own authored block"
    );
    assert_eq!(get_as(&st, "/v1/ws/pages/p2", &alice).await.0, StatusCode::OK);
}

/// restact#251 (regression pin, NO standard change): with inheritance ON, an editor who
/// holds a write grant through the governing anchor (not its owner) must not be able to
/// rewrite `$policy` on a nested object that carries its OWN policy — draft: managing a
/// descendant's policy under a governing anchor "MUST require the anchor's owner". The
/// inheritance-OFF case (the `write` policy governs) is spec-conformant and not tested here.
#[tokio::test]
async fn policy_inheritance_editor_cannot_rewrite_nested_objects_own_policy() {
    let st = auth_state_inherit();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    assert_eq!(
        put_json_as(
            &st,
            "/v1/ws",
            &alice,
            br#"{"$policy":{"inherit":true,"read":["owner","sub:bob"],"write":["owner","sub:bob"],"delete":["owner"]}}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
    // A nested object with its OWN policy that also admits bob to write.
    assert_eq!(
        put_json_as(
            &st,
            "/v1/ws/pages/p9",
            &alice,
            br#"{"body":"x","$policy":{"read":["owner","sub:bob"],"write":["owner","sub:bob"],"delete":["owner"]}}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
    // bob is an editor, not the anchor's owner: rewriting the nested policy is a MANAGE act.
    assert_eq!(
        put_json_as(
            &st,
            "/v1/ws/pages/p9",
            &bob,
            br#"{"$policy":{"read":["public"],"write":["public"],"delete":["public"]}}"#
        )
        .await,
        StatusCode::FORBIDDEN,
        "an editor must not rewrite a governed descendant's own policy"
    );
    // The anchor's owner still can.
    assert_eq!(
        put_json_as(
            &st,
            "/v1/ws/pages/p9",
            &alice,
            br#"{"$policy":{"read":["owner","sub:bob"],"write":["owner"],"delete":["owner"]}}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
}

// ---- Governed creation over HTTP (ADR-0085) --------------------------------

#[tokio::test]
async fn governed_creation_discovery_gated_by_flag() {
    // OFF (either inheritance off, or inheritance on but the gate itself off):
    // the `governed-creation` feature token is absent.
    let off = auth_state();
    let (_, disc_off) = get(&off, "/.well-known/restact").await;
    assert!(
        !disc_off.contains("governed-creation"),
        "token absent with both flags off: {disc_off}"
    );
    let inherit_only = auth_state_inherit();
    let (_, disc_inherit_only) = get(&inherit_only, "/.well-known/restact").await;
    assert!(
        !disc_inherit_only.contains("governed-creation"),
        "token absent with inheritance on but the gate itself off: {disc_inherit_only}"
    );

    // ON: the token is advertised.
    let on = auth_state_governed();
    let (_, disc_on) = get(&on, "/.well-known/restact").await;
    assert!(
        disc_on.contains("governed-creation"),
        "token advertised when the gate is on: {disc_on}"
    );
}

#[tokio::test]
async fn governed_creation_end_to_end_matrix() {
    let st = auth_state_governed();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    let carol = mint(r#"{"sub":"carol","exp":9999999999}"#);

    // A bare create at a path NO anchor covers, with NO $policy in the write:
    // refused (403), never the pre-ADR-0085 204.
    assert_eq!(
        put_json_as(&st, "/v1/zzz/never/seen", &alice, br#"{"body":"squat"}"#).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get_as(&st, "/v1/zzz/never/seen", &alice).await.0,
        StatusCode::NOT_FOUND,
        "the refused create must not exist"
    );

    // Self-anchoring, MARKED: the creating write's OWN $policy (inherit:true)
    // admits the create; the new object becomes a governing anchor for its
    // own subtree.
    assert_eq!(
        put_json_as(
            &st,
            "/v1/ws3",
            &alice,
            br#"{"$policy":{"inherit":true,"read":["owner","sub:bob"],"write":["owner","sub:bob"],"delete":["owner"]}}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        put_json_as(&st, "/v1/ws3/child", &alice, br#"{"body":"under the new anchor"}"#).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        get_as(&st, "/v1/ws3/child", &carol).await.0,
        StatusCode::NOT_FOUND,
        "ws3 governs its own subtree now that it's a marked self-anchor"
    );
    assert_eq!(get_as(&st, "/v1/ws3/child", &bob).await.0, StatusCode::OK);

    // Self-anchoring, UNMARKED: an explicit but unmarked own $policy also
    // admits the create (ADR-0085 D1's deliberate loosening) — but it governs
    // only itself, not a subtree.
    assert_eq!(
        put_json_as(
            &st,
            "/v1/plain2",
            &alice,
            br#"{"$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        get(&st, "/v1/plain2").await.0,
        StatusCode::OK,
        "the unmarked self-anchoring record's own public-read policy took effect"
    );
    // A policy-less child under the unmarked record is NOT governed by it — the
    // gate itself still applies (no anchor covers the child either), so a bare
    // create there is refused just like any other bare create.
    assert_eq!(
        put_json_as(&st, "/v1/plain2/child", &bob, br#"{"body":"x"}"#).await,
        StatusCode::FORBIDDEN,
        "an UNMARKED self-anchor does not extend governance to its children"
    );

    // Rule 5 unaffected: a marked anchor from an EARLIER, ordinary flow (own
    // $policy write, same shape as ADR-0062 rule 5) still governs exactly as
    // without the gate.
    assert_eq!(
        put_json_as(
            &st,
            "/v1/ws4",
            &alice,
            br#"{"$policy":{"inherit":true,"read":["owner","sub:bob"],"write":["owner","sub:bob"],"delete":["owner"]}}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        put_json_as(&st, "/v1/ws4/pages/p1", &carol, br#"{"body":"sneak"}"#).await,
        StatusCode::NOT_FOUND,
        "stranger create under a governed anchor is still absent-indistinguishable"
    );
    assert_eq!(
        put_json_as(&st, "/v1/ws4/pages/p1", &bob, br#"{"body":"legit"}"#).await,
        StatusCode::NO_CONTENT,
        "editor create under a governed anchor is admitted exactly as without the gate"
    );
}

/// Flag OFF (byte-identity leg): the SAME seed and requests the ON matrix
/// refuses now succeed exactly as pre-ADR-0085 — proving the gate changes
/// nothing when disabled. Every pre-existing green test in this file (none of
/// which sets `RESTACT_GOVERNED_CREATION`) is the other half of this proof.
#[tokio::test]
async fn governed_creation_flag_off_leg_is_byte_identical_over_http() {
    let st = auth_state_inherit(); // inheritance on, governed_creation OFF (default)
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    assert_eq!(
        put_json_as(&st, "/v1/zzz/never/seen", &alice, br#"{"body":"squat"}"#).await,
        StatusCode::NO_CONTENT,
        "gate off: the same bare ungoverned create that ADR-0085 refuses succeeds unconditionally"
    );
}

/// The atomic-invocation commit (ADR-0046) + the buffer-time early gate both
/// honor ADR-0085: a verb's FOREIGN `set-at` create at a path no anchor covers
/// is refused (the whole invocation traps — D3, verbs can never self-anchor
/// since they can never write `$policy`), while the SAME shape under a
/// governed anchor commits normally. `invoke` writes ONLY a foreign path (no
/// bound `obj.set`, so the bound object is never part of the commit set —
/// this isolates the FOREIGN creation gate from the bound-instance one, which
/// has its own coverage in `governed_creation_bound_set_create_refuses_ungoverned`).
#[tokio::test]
async fn governed_creation_atomic_foreign_create_refuses_ungoverned() {
    let st = match js_atomic_governed_state() {
        Some(s) => s,
        None => return,
    };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);

    let src = r#"function invoke(i){
        obj.setAt(String(i), "x", "y");
        return "ok";
    }"#;
    let (s, b) = upload_src_as(
        &st,
        "verb=gc:atomic&kind=action&lang=text/javascript",
        &alice,
        "text/javascript",
        src,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");

    // Foreign target is UNGOVERNED (no anchor, no $policy — a verb can never
    // supply one): the invocation traps and the foreign object never lands.
    let (s, b) = post_as(&st, "/v1/gc:atomic", &alice, b"zzz/never/seen").await;
    assert_ne!(s, StatusCode::OK, "the ungoverned foreign create must trap: {b}");
    assert_eq!(get_as(&st, "/v1/zzz/never/seen", &alice).await.0, StatusCode::NOT_FOUND);

    // Foreign target IS under a governed anchor: commits normally, unaffected.
    assert_eq!(
        put_json_as(
            &st,
            "/v1/ws5",
            &alice,
            br#"{"$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
    let (s, b) = post_as(&st, "/v1/gc:atomic", &alice, b"ws5/child").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(get_as(&st, "/v1/ws5/child", &alice).await.0, StatusCode::OK);
}

/// The non-atomic buffered BOUND `object.set` commit path (ADR-0035-adjacent,
/// the conditional-consistency default) also honors ADR-0085: a bound verb
/// creating its own (ungoverned) backing object via `obj.set` has the write
/// silently dropped (best-effort, per-key commit — not a trap), while the same
/// shape under a governed anchor lands normally.
#[tokio::test]
async fn governed_creation_bound_set_create_refuses_ungoverned() {
    let st = match js_governed_state() {
        Some(s) => s,
        None => return,
    };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);

    let src = r#"function invoke(i){ obj.set("body", "hi"); return "ok"; }"#;
    let (s, b) = upload_src_as(
        &st,
        "verb=zzz/never/seen:make&kind=action&lang=text/javascript",
        &alice,
        "text/javascript",
        src,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");

    // The invocation itself succeeds (best-effort commit, not a trap) but the
    // bound object is never actually created — the create was dropped.
    let (s, b) = post_as(&st, "/v1/zzz/never/seen:make", &alice, b"").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(
        get_as(&st, "/v1/zzz/never/seen", &alice).await.0,
        StatusCode::NOT_FOUND,
        "the bound create was silently dropped (ungoverned, gate on)"
    );

    // Under a governed anchor, the same shape lands.
    assert_eq!(
        put_json_as(
            &st,
            "/v1/ws6",
            &alice,
            br#"{"$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
    let (s, b) = upload_src_as(
        &st,
        "verb=ws6/thing:make&kind=action&lang=text/javascript",
        &alice,
        "text/javascript",
        src,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = post_as(&st, "/v1/ws6/thing:make", &alice, b"").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(get_as(&st, "/v1/ws6/thing", &alice).await.0, StatusCode::OK);
}

/// ADR-0064 (amends ADR-0062): rewriting/re-marking/un-marking/clearing a
/// governing ANCHOR's own `$policy` is a MANAGE act requiring the anchor's own
/// owner, not mere `write`-list membership — closing the seizure hole where a
/// write-admitted non-owner editor could rewrite the anchor's grant matrix (or
/// un-mark it) and take over governance of the whole tree.
#[tokio::test]
async fn adr64_manage_gates_the_anchors_own_policy_rewrite() {
    let st = auth_state_inherit();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);

    // Alice creates a marked workspace root; bob is admitted to write (an
    // ordinary "share the tree" grant — the scenario this ADR protects).
    assert_eq!(
        put_json_as(
            &st,
            "/v1/ws",
            &alice,
            br#"{"$policy":{"inherit":true,"read":["owner","sub:bob"],"write":["owner","sub:bob"],"delete":["owner"]}}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );

    // (b) bob, write-admitted, may still write an ordinary data property on the
    // anchor itself.
    assert_eq!(
        put_json_as(&st, "/v1/ws", &bob, br#"{"title":"shared workspace"}"#).await,
        StatusCode::NO_CONTENT,
        "a write-admitted editor may still write ordinary data properties on the anchor"
    );

    // (b) bob may NOT rewrite the anchor's own $policy to seize governance
    // (e.g. dropping alice from the grant matrix).
    assert_eq!(
        put_json_as(
            &st,
            "/v1/ws",
            &bob,
            br#"{"$policy":{"inherit":true,"read":["sub:bob"],"write":["sub:bob"],"delete":["sub:bob"]}}"#
        )
        .await,
        StatusCode::FORBIDDEN,
        "a write-admitted non-owner must not rewrite the anchor's own $policy (governance seizure)"
    );

    // (c) bob may not UN-MARK it either (drop the `inherit` marker while
    // otherwise keeping the shape) — the gate keys on the CURRENT stored
    // record, not what the incoming payload claims.
    assert_eq!(
        put_json_as(
            &st,
            "/v1/ws",
            &bob,
            br#"{"$policy":{"read":["sub:bob"],"write":["sub:bob"],"delete":["sub:bob"]}}"#
        )
        .await,
        StatusCode::FORBIDDEN,
        "a write-admitted non-owner must not un-mark the anchor either"
    );

    // (a) The anchor's own owner (alice) MAY rewrite its marked $policy...
    assert_eq!(
        put_json_as(
            &st,
            "/v1/ws",
            &alice,
            br#"{"$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}"#
        )
        .await,
        StatusCode::NO_CONTENT,
        "the anchor's own owner may rewrite its marked $policy"
    );
    // ...and may `{}`-clear it.
    assert_eq!(
        put_json_as(&st, "/v1/ws", &alice, br#"{"$policy":{}}"#).await,
        StatusCode::NO_CONTENT,
        "the anchor's own owner may clear its marked $policy"
    );
}

/// ADR-0064 compatibility pin: with the feature flag OFF, a write-admitted
/// editor's rewrite of an (inert, never-live) marked record behaves exactly as
/// at the pre-ADR-0064 rev — allowed, because the manage-tightening gate never
/// fires when `RESTACT_POLICY_INHERITANCE` is off.
#[tokio::test]
async fn adr64_flag_off_anchor_policy_rewrite_is_byte_identical_to_pre_adr64() {
    let st = auth_state(); // inheritance OFF
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    assert_eq!(
        put_json_as(
            &st,
            "/v1/ws",
            &alice,
            br#"{"$policy":{"inherit":true,"read":["owner","sub:bob"],"write":["owner","sub:bob"],"delete":["owner"]}}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        put_json_as(
            &st,
            "/v1/ws",
            &bob,
            br#"{"$policy":{"read":["sub:bob"],"write":["sub:bob"],"delete":["sub:bob"]}}"#
        )
        .await,
        StatusCode::NO_CONTENT,
        "flag off → the tightening never fires; a write-admitted editor may rewrite even a marked record"
    );
}

#[tokio::test]
async fn object_query_filter_and_read_mask() {
    // MIN-12: the object-query (`filter=`/`read_mask=`, ADR-0038) had no unit coverage.
    let st = fresh_state();
    assert_eq!(
        send(&st, put_json("/v1/q/1", br#"{"group":"a","name":"one"}"#))
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        send(&st, put_json("/v1/q/2", br#"{"group":"b","name":"two"}"#))
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    // filter keeps only the matching object; read_mask projects the named property.
    let (s, b) = get(&st, "/v1?filter=group=a&read_mask=name").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let v: serde_json::Value = serde_json::from_str(&b).unwrap();
    let objs = v["objects"].as_array().unwrap();
    assert_eq!(objs.len(), 1, "filter group=a keeps only q/1: {b}");
    assert_eq!(objs[0]["path"], "q/1");
    assert_eq!(
        objs[0]["values"]["name"], "one",
        "read_mask projects name: {b}"
    );
    // A malformed filter (no `=`) is a client error, not an empty result.
    assert_eq!(get(&st, "/v1?filter=oops").await.0, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn object_listing_paginates() {
    // pageSize caps per-request work; a full page carries a continuation token and
    // resuming after it returns the rest with no further token (review PERF-1).
    let st = fresh_state();
    for p in ["a/1", "a/2", "a/3"] {
        let (s, _, _) = send(&st, put_json(&format!("/v1/{p}"), br#"{"k":"v"}"#)).await;
        assert_eq!(s, StatusCode::NO_CONTENT);
    }
    let (s, b) = get(&st, "/v1?pageSize=2").await;
    assert_eq!(s, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&b).unwrap();
    assert_eq!(v["objects"].as_array().unwrap().len(), 2, "{b}");
    let tok = v["nextPageToken"]
        .as_str()
        .expect("a full page carries nextPageToken");
    // restact#291/#380: the token is sealed. The old pin (`tok == "a/2"`) was the
    // disclosure: a bare last-examined path, readable and forgeable by anyone.
    assert!(
        !tok.is_empty()
            && tok.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'),
        "the token is base64url without padding: {tok}"
    );
    assert!(!tok.contains("a/2"), "the token must not carry the position in the clear: {tok}");

    let (s, b) = get(&st, &format!("/v1?pageSize=2&pageToken={tok}")).await;
    assert_eq!(s, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&b).unwrap();
    let paths: Vec<&str> = v["objects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, vec!["a/3"], "{b}");
    assert!(
        v.get("nextPageToken").is_none(),
        "no token on the last page: {b}"
    );

    // Page size is NOT bound into the token: 2 then 1 still resumes correctly.
    let (s, b) = get(&st, "/v1?pageSize=2").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let v: serde_json::Value = serde_json::from_str(&b).unwrap();
    let tok = v["nextPageToken"].as_str().expect("token").to_string();
    let (s, b) = get(&st, &format!("/v1?pageSize=1&pageToken={tok}")).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let v: serde_json::Value = serde_json::from_str(&b).unwrap();
    let paths: Vec<&str> = v["objects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, vec!["a/3"], "changing pageSize between pages keeps working: {b}");
}

/// Seed `a/1..a/3` (all `k=v`) and return the state.
async fn sealed_listing_fixture() -> Arc<AppState> {
    let st = fresh_state();
    for p in ["a/1", "a/2", "a/3"] {
        let (s, _, _) = send(&st, put_json(&format!("/v1/{p}"), br#"{"k":"v"}"#)).await;
        assert_eq!(s, StatusCode::NO_CONTENT);
    }
    st
}

fn listing_token(body: &str) -> String {
    let v: serde_json::Value = serde_json::from_str(body).unwrap();
    v["nextPageToken"]
        .as_str()
        .unwrap_or_else(|| panic!("expected a nextPageToken in {body}"))
        .to_string()
}

fn assert_invalid_input(s: StatusCode, b: &str, what: &str) {
    assert_eq!(s, StatusCode::BAD_REQUEST, "{what}: {b}");
    assert!(b.contains("\"restact_code\":\"invalid-input\""), "{what}: {b}");
}

#[tokio::test]
async fn listing_refuses_a_client_built_page_token() {
    // restact#291/#380: `?pageToken=a/2` used to work: the token was the bare path.
    let st = sealed_listing_fixture().await;
    let (s, b) = get(&st, "/v1?pageSize=2&pageToken=a/2").await;
    assert_invalid_input(s, &b, "a plain path is not a token");
}

#[tokio::test]
async fn listing_refuses_a_tampered_page_token() {
    let st = sealed_listing_fixture().await;
    let (s, b) = get(&st, "/v1?pageSize=1").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let tok = listing_token(&b);
    let (s, b) = get(&st, &format!("/v1?pageSize=1&pageToken={tok}")).await;
    assert_eq!(s, StatusCode::OK, "control: the issued token is accepted: {b}");
    let mut chars: Vec<char> = tok.chars().collect();
    let mid = chars.len() / 2;
    chars[mid] = if chars[mid] == 'A' { 'B' } else { 'A' };
    let bad: String = chars.into_iter().collect();
    let (s, b) = get(&st, &format!("/v1?pageSize=1&pageToken={bad}")).await;
    assert_invalid_input(s, &b, "one changed character");
}

#[tokio::test]
async fn listing_token_is_bound_to_its_filter() {
    let st = sealed_listing_fixture().await;
    let (s, b) = get(&st, "/v1?pageSize=1&filter=k=v").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let tok = listing_token(&b);
    let (s, b) = get(&st, &format!("/v1?pageSize=1&filter=k=v&pageToken={tok}")).await;
    assert_eq!(s, StatusCode::OK, "same filter is accepted: {b}");
    let (s, b) = get(&st, &format!("/v1?pageSize=1&pageToken={tok}")).await;
    assert_invalid_input(s, &b, "token presented without the filter");
    let (s, b) = get(&st, &format!("/v1?pageSize=1&filter=k=w&pageToken={tok}")).await;
    assert_invalid_input(s, &b, "token presented with another filter");
}

#[tokio::test]
async fn listing_empty_page_token_is_the_first_page() {
    let st = sealed_listing_fixture().await;
    let (s, b) = get(&st, "/v1?pageSize=2&pageToken=").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let v: serde_json::Value = serde_json::from_str(&b).unwrap();
    let paths: Vec<&str> =
        v["objects"].as_array().unwrap().iter().map(|o| o["path"].as_str().unwrap()).collect();
    assert_eq!(paths, vec!["a/1", "a/2"], "an empty pageToken is the first page: {b}");
}

#[tokio::test]
async fn listing_malformed_filter_is_checked_before_the_token() {
    let st = sealed_listing_fixture().await;
    let (s, b) = get(&st, "/v1?filter=oops&pageToken=garbage").await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    assert!(b.contains("\"restact_code\":\"invalid-filter\""), "filter first: {b}");
}

#[tokio::test]
async fn listing_token_is_bound_to_the_caller_subject() {
    let st = auth_state();
    let alice = tok("alice");
    for p in ["pub/1", "pub/2", "pub/3"] {
        let s = put_json_as(
            &st,
            &format!("/v1/{p}"),
            &alice,
            br#"{"k":"v","$policy":{"read":["public"],"write":["owner"]}}"#,
        )
        .await;
        assert_eq!(s, StatusCode::NO_CONTENT, "seed {p}");
    }
    let (s, b) = get_as(&st, "/v1?pageSize=1", &alice).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let alice_tok = listing_token(&b);
    let (s, b) = get_as(&st, &format!("/v1?pageSize=1&pageToken={alice_tok}"), &alice).await;
    assert_eq!(s, StatusCode::OK, "alice resumes her own token: {b}");
    let (s, b) =
        get_as(&st, &format!("/v1?pageSize=1&pageToken={alice_tok}"), &tok("bob")).await;
    assert_invalid_input(s, &b, "bob presenting alice's token");
    let (s, b) = get(&st, &format!("/v1?pageSize=1&pageToken={alice_tok}")).await;
    assert_invalid_input(s, &b, "anonymous presenting alice's token");

    // Anonymous is its own subject: its token works for another anonymous request.
    let (s, b) = get(&st, "/v1?pageSize=1").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let anon_tok = listing_token(&b);
    let (s, b) = get(&st, &format!("/v1?pageSize=1&pageToken={anon_tok}")).await;
    assert_eq!(s, StatusCode::OK, "an anonymous token works for anonymous: {b}");
    let (s, b) = get_as(&st, &format!("/v1?pageSize=1&pageToken={anon_tok}"), &alice).await;
    assert_invalid_input(s, &b, "alice presenting an anonymous token");
}


// =========================================================================
// restact#456 / ADR-0028 amendment (L1-L11): the `prefix` parameter on `GET /v1`
// =========================================================================

const PFX_TOKEN_DETAIL: &str = "not a token this server issued";

/// Seed `a`, `a/1..a/3`, `a/x/1`, `ab/1`, `b/1` (all `k=v`). Byte order is
/// `a, a/1, a/2, a/3, a/x/1, ab/1, b/1`.
async fn prefix_fixture() -> Arc<AppState> {
    let st = fresh_state();
    for p in ["a", "a/1", "a/2", "a/3", "a/x/1", "ab/1", "b/1"] {
        let (s, _, _) = send(&st, put_json(&format!("/v1/{p}"), br#"{"k":"v"}"#)).await;
        assert_eq!(s, StatusCode::NO_CONTENT, "seed {p}");
    }
    st
}

fn listing_paths(body: &str) -> Vec<String> {
    let v: serde_json::Value = serde_json::from_str(body).unwrap_or_else(|e| panic!("{e}: {body}"));
    v["objects"]
        .as_array()
        .unwrap_or_else(|| panic!("no objects array: {body}"))
        .iter()
        .map(|o| o["path"].as_str().unwrap().to_string())
        .collect()
}

fn problem_detail(body: &str) -> String {
    let v: serde_json::Value = serde_json::from_str(body).unwrap_or_else(|e| panic!("{e}: {body}"));
    v["detail"].as_str().unwrap_or_default().to_string()
}

async fn prefix_paths(st: &Arc<AppState>, query: &str) -> Vec<String> {
    let (s, b) = get(st, &format!("/v1?{query}")).await;
    assert_eq!(s, StatusCode::OK, "{query}: {b}");
    listing_paths(&b)
}

#[tokio::test]
async fn listing_prefix_narrows_to_the_subtree() {
    let st = prefix_fixture().await;
    assert_eq!(prefix_paths(&st, "prefix=a/").await, ["a/1", "a/2", "a/3", "a/x/1"]);
    assert_eq!(prefix_paths(&st, "prefix=a/x/").await, ["a/x/1"]);
    assert_eq!(prefix_paths(&st, "prefix=ab/").await, ["ab/1"]);
    let (s, b) = get(&st, "/v1?prefix=c/").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(listing_paths(&b).is_empty(), "{b}");
    assert!(!b.contains("nextPageToken"), "{b}");
    assert!(prefix_paths(&st, "prefix=A/").await.is_empty(), "case-sensitive");
}

#[tokio::test]
async fn listing_prefix_empty_is_the_whole_listing() {
    let st = prefix_fixture().await;
    let all = prefix_paths(&st, "").await;
    assert_eq!(all.len(), 7, "{all:?}");
    assert_eq!(prefix_paths(&st, "prefix=").await, all, "prefix= is no prefix");

    let (s, b) = get(&st, "/v1?prefix=&pageSize=2").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let t = listing_token(&b);
    let (s, b) = get(&st, &format!("/v1?pageSize=2&pageToken={t}")).await;
    assert_eq!(s, StatusCode::OK, "token from prefix= accepted with no prefix: {b}");
    let (s, b) = get(&st, "/v1?pageSize=2").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let t = listing_token(&b);
    let (s, b) = get(&st, &format!("/v1?prefix=&pageSize=2&pageToken={t}")).await;
    assert_eq!(s, StatusCode::OK, "token from no prefix accepted with prefix=: {b}");
}

#[tokio::test]
async fn listing_prefix_requires_a_trailing_slash() {
    let st = prefix_fixture().await;
    for p in ["a", "ab", "a/x", "zq9"] {
        let (s, b) = get(&st, &format!("/v1?prefix={p}")).await;
        assert_invalid_input(s, &b, p);
    }
    let (_, b) = get(&st, "/v1?prefix=zq9").await;
    assert!(!b.contains("zq9"), "the value is never echoed: {b}");
    let (_, other) = get(&st, "/v1?prefix=/a/").await;
    assert_ne!(
        problem_detail(&b),
        problem_detail(&other),
        "missing trailing slash and unbeginnable prefix are distinct refusals"
    );
}

#[tokio::test]
async fn listing_prefix_refuses_paths_no_object_can_begin() {
    let st = prefix_fixture().await;
    for p in ["/a/", "/", "a//", "a//b/", "@x/", "a/@/", "a/@x/", "a%00/"] {
        let (s, b) = get(&st, &format!("/v1?prefix={p}")).await;
        assert_invalid_input(s, &b, p);
    }
    for p in ["a//b/", "@x/"] {
        let (_, b) = get(&st, &format!("/v1?prefix={p}")).await;
        assert!(!b.contains(p), "the value is never echoed ({p}): {b}");
    }
}

#[tokio::test]
async fn listing_prefix_accepts_other_characters() {
    let st = prefix_fixture().await;
    let long = format!("{}/", "x".repeat(4095));
    for p in ["a@/", "a%20b/", "a:b/", "a%01b/", long.as_str()] {
        let (s, b) = get(&st, &format!("/v1?prefix={p}")).await;
        assert_eq!(s, StatusCode::OK, "{}: {b}", &p[..p.len().min(20)]);
    }
}

#[tokio::test]
async fn listing_prefix_value_is_form_decoded() {
    let st = fresh_state();
    for p in ["p+q/1", "p%20q/1"] {
        let (s, _, _) = send(&st, put_json(&format!("/v1/{p}"), br#"{"k":"v"}"#)).await;
        assert_eq!(s, StatusCode::NO_CONTENT, "seed {p}");
    }
    let (s, b) = get(&st, "/v1/p+q/1").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, b) = get(&st, "/v1/p%20q/1").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(prefix_paths(&st, "prefix=p%2Bq/").await, ["p+q/1"]);
    assert_eq!(prefix_paths(&st, "prefix=p+q/").await, ["p q/1"]);
    assert_eq!(prefix_paths(&st, "prefix=p%20q/").await, ["p q/1"]);
}

#[tokio::test]
async fn listing_prefix_is_not_normalised() {
    let st = fresh_state();
    for p in ["%C3%A9/1", "e%CC%81/1"] {
        let (s, _, _) = send(&st, put_json(&format!("/v1/{p}"), br#"{"k":"v"}"#)).await;
        assert_eq!(s, StatusCode::NO_CONTENT, "seed {p}");
    }
    assert_eq!(prefix_paths(&st, "prefix=%C3%A9/").await, ["\u{e9}/1"]);
    assert_eq!(prefix_paths(&st, "prefix=e%CC%81/").await, ["e\u{301}/1"]);
}

#[tokio::test]
async fn listing_prefix_filter_is_checked_first() {
    let st = prefix_fixture().await;
    let (s, b) = get(&st, "/v1?filter=oops&prefix=/a/").await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    assert!(b.contains("\"restact_code\":\"invalid-filter\""), "filter first: {b}");
}

#[tokio::test]
async fn listing_prefix_is_checked_before_the_token() {
    let st = prefix_fixture().await;
    let (s, b) = get(&st, "/v1?prefix=/a/&pageToken=garbage").await;
    assert_invalid_input(s, &b, "bad prefix");
    assert!(
        !problem_detail(&b).contains(PFX_TOKEN_DETAIL),
        "the prefix check must fire, not the token's: {b}"
    );
}

#[tokio::test]
async fn listing_prefix_binds_the_token() {
    let st = prefix_fixture().await;
    let (s, b) = get(&st, "/v1?prefix=a/&pageSize=1").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(listing_paths(&b), ["a/1"]);
    let t = listing_token(&b);
    let (s, b) = get(&st, &format!("/v1?prefix=a/&pageSize=1&pageToken={t}")).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(listing_paths(&b), ["a/2"]);
    for q in ["prefix=b/&", "prefix=a/x/&", ""] {
        let (s, b) = get(&st, &format!("/v1?{q}pageSize=1&pageToken={t}")).await;
        assert_invalid_input(s, &b, q);
        assert!(problem_detail(&b).contains(PFX_TOKEN_DETAIL), "token refusal for {q}: {b}");
    }
}

#[tokio::test]
async fn listing_prefix_pages_every_row_once() {
    let st = prefix_fixture().await;
    let mut got = Vec::new();
    let mut token: Option<String> = None;
    for page in 0..10 {
        let size = if page < 2 { 1 } else { 2 };
        let uri = match &token {
            Some(t) => format!("/v1?prefix=a/&pageSize={size}&pageToken={t}"),
            None => format!("/v1?prefix=a/&pageSize={size}"),
        };
        let (s, b) = get(&st, &uri).await;
        assert_eq!(s, StatusCode::OK, "{b}");
        got.extend(listing_paths(&b));
        let v: serde_json::Value = serde_json::from_str(&b).unwrap();
        token = v["nextPageToken"].as_str().map(str::to_string);
        if token.is_none() {
            break;
        }
    }
    assert!(token.is_none(), "walk must end without a token");
    assert_eq!(got, ["a/1", "a/2", "a/3", "a/x/1"]);
}

#[tokio::test]
async fn listing_prefix_composes_with_filter_and_read_mask() {
    let st = prefix_fixture().await;
    let (s, _, _) = send(&st, put_json("/v1/a/4", br#"{"k":"w","t":"x"}"#)).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, b) = get(&st, "/v1?prefix=a/&filter=k=v&read_mask=k").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(listing_paths(&b), ["a/1", "a/2", "a/3", "a/x/1"], "{b}");
    let v: serde_json::Value = serde_json::from_str(&b).unwrap();
    for o in v["objects"].as_array().unwrap() {
        assert_eq!(o["values"]["k"], "v", "{b}");
    }
}

#[tokio::test]
async fn listing_prefix_never_widens_under_auth() {
    let st = auth_state();
    let alice = tok("alice");
    let bob = tok("bob");
    assert_eq!(
        put_json_as(&st, "/v1/vault/1", &alice,
            br#"{"sec":"s","$policy":{"read":["owner"],"write":["owner"]}}"#).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        put_json_as(&st, "/v1/vault/2", &alice,
            br#"{"sec":"s","$policy":{"read":["public"],"write":["owner"]}}"#).await,
        StatusCode::NO_CONTENT
    );
    let (s, b) = get_as(&st, "/v1?prefix=vault/", &bob).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(listing_paths(&b), ["vault/2"], "bob: {b}");
    let (s, b) = get(&st, "/v1?prefix=vault/").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(listing_paths(&b), ["vault/2"], "anonymous: {b}");
    let (s, b) = get_as(&st, "/v1?prefix=vault/", &alice).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(listing_paths(&b), ["vault/1", "vault/2"], "alice: {b}");

    let (s, b) = get_as(&st, "/v1?prefix=vault/&pageSize=1", &alice).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let t = listing_token(&b);
    let (s, b) = get_as(&st, &format!("/v1?prefix=vault/&pageSize=1&pageToken={t}"), &alice).await;
    assert_eq!(s, StatusCode::OK, "control: alice resumes: {b}");
    let (s, b) = get_as(&st, &format!("/v1?prefix=vault/&pageSize=1&pageToken={t}"), &bob).await;
    assert_invalid_input(s, &b, "bob presenting alice's token under the same prefix");
}

#[tokio::test]
async fn listing_prefix_sub_token_still_refused() {
    let st = auth_state();
    let alice = tok("alice");
    assert_eq!(
        put_json_as(&st, "/v1/ws/1", &alice, br#"{"name":"one"}"#).await,
        StatusCode::NO_CONTENT
    );
    let v = mint_sub_token_as(&st, &alice, &serde_json::json!({"prefix": "ws/1"})).await;
    let sub = v["token"].as_str().unwrap();
    let (s, b) = get_as(&st, "/v1?prefix=ws/1/", sub).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
    let (s, b) = get_as(&st, "/v1", sub).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
}
/// restact#291: the page-token key is host-private. Walk the whole `GET /v1` listing
/// (following every token) on a MemStore- and an FsStore-backed host: no entry names the
/// key file, no body carries the key (hex or either base64 alphabet), the data plane has
/// no `page-token.key` noun, and neither discovery nor `/openapi.json` mentions the key.
async fn assert_page_token_key_unreachable(store: Arc<dyn crate::store::Store>) {
    use base64::Engine;
    let exec = WasmtimeExecutor::new(store.clone()).expect("build executor");
    let st = mk_state(Arc::new(exec), None, Default::default());
    for p in ["w/1", "w/2", "w/3", "w/4"] {
        let (s, _, _) = send(&st, put_json(&format!("/v1/{p}"), br#"{"k":"v"}"#)).await;
        assert_eq!(s, StatusCode::NO_CONTENT);
    }
    // The stored key (insert-if-absent returns the existing one, not this argument).
    let key = store.page_token_key(&[0u8; 32]).expect("the host created its key at build");
    assert_ne!(*key, [0u8; 32], "precondition: the stored key is the host's, not our probe");
    let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
    let b64s = base64::engine::general_purpose::STANDARD.encode(*key);
    let b64u = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(*key);
    let needles = [hex, b64s, b64u];

    let mut bodies = Vec::new();
    let mut token: Option<String> = None;
    for _ in 0..20 {
        let uri = match &token {
            Some(t) => format!("/v1?pageSize=1&pageToken={t}"),
            None => "/v1?pageSize=1".to_string(),
        };
        let (s, b) = get(&st, &uri).await;
        assert_eq!(s, StatusCode::OK, "{b}");
        let v: serde_json::Value = serde_json::from_str(&b).unwrap();
        for o in v["objects"].as_array().unwrap() {
            let path = o["path"].as_str().unwrap();
            assert!(!path.contains("page-token"), "listing names the key: {path}");
        }
        bodies.push(b);
        match v["nextPageToken"].as_str() {
            Some(t) => token = Some(t.to_string()),
            None => break,
        }
    }
    assert!(bodies.len() >= 4, "the walk visited every page: {}", bodies.len());
    let (s, _) = get(&st, "/v1/page-token.key").await;
    assert_eq!(s, StatusCode::NOT_FOUND, "no data-plane noun for the key file");
    let (_, disc) = get(&st, "/.well-known/restact").await;
    let (_, openapi) = get(&st, "/openapi.json").await;
    for b in bodies.iter().chain([&disc, &openapi]) {
        for n in &needles {
            assert!(!b.contains(n.as_str()), "a response carries the page-token key");
        }
    }
    for (what, b) in [("discovery", &disc), ("openapi", &openapi)] {
        assert!(!b.contains("page-token"), "{what} mentions page-token");
        assert!(!b.contains("host_keys"), "{what} mentions host_keys");
    }
}

#[tokio::test]
async fn page_token_key_is_unreachable_on_a_mem_host() {
    let store = Arc::new(MemStore::new());
    assert_page_token_key_unreachable(store.clone()).await;
}

#[tokio::test]
async fn page_token_key_is_unreachable_on_an_fs_host() {
    let data = tempfile::tempdir().unwrap();
    let store = Arc::new(crate::store::FsStore::open(data.path()).unwrap());
    assert_page_token_key_unreachable(store.clone()).await;
    assert!(data.path().join("page-token.key").exists(), "the Fs host persisted its key");
}

#[test]
fn object_paths_filters_to_addressable() {
    use crate::store::Store;
    // object_paths drops the `@` namespace and empty-segment paths but keeps an
    // ordinary special char (a quote) — pins the addressability contract (T-F7).
    let store = Arc::new(MemStore::new());
    let mut a = std::collections::BTreeMap::new();
    a.insert("k".to_string(), "v".to_string());
    for p in ["counters/1", "@shared/x", "foo/a'b", "a//b", "/a", "a/"] {
        store.put_attrs(p, &a).unwrap();
    }
    let exec = WasmtimeExecutor::new(store).expect("build executor");
    assert_eq!(
        exec.object_paths(),
        vec!["counters/1".to_string(), "foo/a'b".to_string()]
    );
}

#[test]
fn object_paths_excludes_shared_namespace() {
    use crate::store::Store;
    // The store holds both concrete object paths and the internal `@shared/<def>`
    // keys; `object_paths` filters out the non-addressable `@` namespace so a
    // listing can never name an internal storage key (ADR-0028 / review C1).
    let store = Arc::new(MemStore::new());
    let mut a = std::collections::BTreeMap::new();
    a.insert("k".to_string(), "v".to_string());
    store.put_attrs("counters/1", &a).unwrap();
    store.put_attrs("@shared/counters/{id}", &a).unwrap();
    let exec = WasmtimeExecutor::new(store).expect("build executor");
    assert_eq!(exec.object_paths(), vec!["counters/1".to_string()]);
}

#[test]
fn native_verb_dispatches_and_queries_as_caller() {
    // ADR-0052: a native (host-implemented) verb resolves + invokes through the normal
    // path, reads its caller via `identity`, and uses the ordered `query` capability
    // ACL-filtered AS the caller — exactly like a wasm verb.
    use crate::store::Store;
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let put = |p: &str, ts: &str| {
        let mut a = std::collections::BTreeMap::new();
        a.insert("ts".to_string(), ts.to_string());
        store.put_attrs(p, &a).unwrap();
    };
    put("feed/alice/2", "2026-01-02");
    put("feed/alice/1", "2026-01-01");

    let exec = WasmtimeExecutor::new(store).expect("build executor");

    // A native FUNCTION: returns the caller's subject + the timeline paths under
    // `feed/`, ordered by `ts` ascending (the `feed:candidates` shape in miniature).
    let handler: crate::wasm_exec::NativeHandler =
        std::sync::Arc::new(|ctx: &mut crate::wasm_exec::NativeCtx| {
            let subject = ctx.subject().unwrap_or_else(|| "anonymous".to_string());
            let (rows, _next) = ctx.query("feed/", Some("ts"), false, None, 10, None)?;
            let paths: Vec<String> = rows.iter().map(|r| r.path.clone()).collect();
            let out = serde_json::json!({ "subject": subject, "paths": paths });
            Ok(serde_json::to_vec(&out).unwrap_or_default())
        });
    exec.register_native_verb(
        ":feed",
        crate::wasm_exec::NativeVerbSpec::new(
            crate::wasm_exec::VerbKind::Function,
            crate::policy::Policy::default_for("anonymous"),
        ),
        handler,
    );

    // Resolves + appears in discovery.
    assert!(exec.descriptors().iter().any(|d| d.route == ":feed"));

    // Invoke as anonymous: public-read items, ordered chronologically by `ts`.
    let out = exec
        .invoke(
            ":feed",
            Some(crate::wasm_exec::VerbKind::Function),
            &crate::auth::Principal::anonymous(),
            Vec::new(),
        )
        .expect("native invoke ok");
    let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v["subject"], "anonymous");
    assert_eq!(v["paths"], serde_json::json!(["feed/alice/1", "feed/alice/2"]));
}

#[test]
fn binary_object_value_round_trips_and_native_get_bytes_reads_it() {
    // ADR-0053: a binary object value stored as a content-addressed blob +
    // `$blob` reference round-trips via the executor, and a native verb reads it back
    // with `get_bytes` (run-as-caller).
    use crate::store::Store;
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("build executor");
    let anon = crate::auth::Principal::anonymous();

    let png = b"\x89PNG\r\n\x1a\nbits".to_vec();
    let created = exec
        .object_put_blob("media/logo", &anon, "image/png", png.clone())
        .expect("put blob");
    assert!(created, "first write creates the object");
    let (ct, back) = exec.object_get_blob("media/logo", &anon).expect("get blob");
    assert_eq!(ct, "image/png");
    assert_eq!(back, png);

    // A native FUNCTION reads the blob via `get_bytes` and reports its type + size.
    let handler: crate::wasm_exec::NativeHandler =
        std::sync::Arc::new(|ctx: &mut crate::wasm_exec::NativeCtx| {
            let (ct, bytes) = ctx.get_bytes("media/logo").unwrap_or_default();
            let out = serde_json::json!({ "type": ct, "size": bytes.len() });
            Ok(serde_json::to_vec(&out).unwrap_or_default())
        });
    exec.register_native_verb(
        "media:info",
        crate::wasm_exec::NativeVerbSpec::new(
            crate::wasm_exec::VerbKind::Function,
            crate::policy::Policy::default_for("anonymous"),
        ),
        handler,
    );
    let out = exec
        .invoke(
            "media:info",
            Some(crate::wasm_exec::VerbKind::Function),
            &anon,
            Vec::new(),
        )
        .expect("native invoke ok");
    let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v["type"], "image/png");
    assert_eq!(v["size"], png.len());
}

// ---- native verbs + binary: security / capability coverage (ADR-0052/0053) -----

fn subj(s: &str) -> crate::auth::Principal {
    crate::auth::Principal {
        subject: Some(s.to_string()),
        scopes: vec![],
        roles: vec![],
        groups: vec![],
        claims: std::collections::BTreeMap::new(),
        sub_scope: None,
    }
}

#[test]
fn native_query_excludes_objects_the_caller_cannot_read() {
    // The run-as-caller scoping of the native `query` capability: an object whose
    // `$policy.read` denies the caller is absent from the result (no info leak).
    use crate::store::Store;
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let mut pub_o = std::collections::BTreeMap::new();
    pub_o.insert("k".to_string(), "v".to_string());
    store.put_attrs("pub/1", &pub_o).unwrap();
    let mut sec = std::collections::BTreeMap::new();
    sec.insert("$owner".to_string(), "alice".to_string());
    sec.insert("$policy".to_string(), r#"{"read":["sub:alice"]}"#.to_string());
    sec.insert("k".to_string(), "v".to_string());
    store.put_attrs("sec/1", &sec).unwrap();

    let exec = WasmtimeExecutor::new(store).expect("build executor");
    let handler: crate::wasm_exec::NativeHandler =
        std::sync::Arc::new(|ctx: &mut crate::wasm_exec::NativeCtx| {
            let (rows, _) = ctx.query("", None, false, None, 100, None)?;
            let paths: Vec<String> = rows.iter().map(|r| r.path.clone()).collect();
            Ok(serde_json::to_vec(&paths).unwrap_or_default())
        });
    exec.register_native_verb(
        ":ls",
        crate::wasm_exec::NativeVerbSpec::new(
            crate::wasm_exec::VerbKind::Function,
            crate::policy::Policy::default_for("anonymous"),
        ),
        handler,
    );
    let run = |p: &crate::auth::Principal| -> Vec<String> {
        let out = exec
            .invoke(":ls", Some(crate::wasm_exec::VerbKind::Function), p, Vec::new())
            .expect("ok");
        serde_json::from_slice(&out).unwrap()
    };
    assert_eq!(run(&subj("alice")), vec!["pub/1", "sec/1"]); // alice reads both
    assert_eq!(run(&subj("bob")), vec!["pub/1"]); // bob: sec/1 is read-denied
}

#[test]
fn native_function_may_not_write_object_data() {
    // Function purity (C2) for native verbs: a native FUNCTION that calls `set` is
    // refused `forbidden-side-effect`, exactly like a wasm function.
    let store: Arc<dyn crate::store::Store> = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("build");
    let handler: crate::wasm_exec::NativeHandler =
        std::sync::Arc::new(|ctx: &mut crate::wasm_exec::NativeCtx| {
            let code = ctx.set("x", "1").err().map(|e| e.code).unwrap_or_default();
            Ok(serde_json::to_vec(&serde_json::json!({ "code": code })).unwrap_or_default())
        });
    let mut spec = crate::wasm_exec::NativeVerbSpec::new(
        crate::wasm_exec::VerbKind::Function,
        crate::policy::Policy::default_for("anonymous"),
    );
    spec.granted_data = true;
    exec.register_native_verb("obj/{id}:peek", spec, handler);
    let out = exec
        .invoke(
            "obj/1:peek",
            Some(crate::wasm_exec::VerbKind::Function),
            &crate::auth::Principal::anonymous(),
            Vec::new(),
        )
        .expect("ok");
    let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v["code"], "forbidden-side-effect");
}

#[test]
fn native_verb_composes_declared_verb_and_rejects_undeclared() {
    // Native compose flows through `invoke_core` with the same deny-by-default
    // `allowed_calls` gating + attenuation as a wasm verb.
    let store: Arc<dyn crate::store::Store> = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("build");
    let target: crate::wasm_exec::NativeHandler = std::sync::Arc::new(|_ctx| Ok(b"ran".to_vec()));
    exec.register_native_verb(
        "target:run",
        crate::wasm_exec::NativeVerbSpec::new(
            crate::wasm_exec::VerbKind::Action,
            crate::policy::Policy::default_for("anonymous"),
        ),
        target,
    );
    // Declares the call → composes successfully.
    let good: crate::wasm_exec::NativeHandler =
        std::sync::Arc::new(|ctx: &mut crate::wasm_exec::NativeCtx| ctx.compose("target:run", Vec::new()));
    let mut gspec = crate::wasm_exec::NativeVerbSpec::new(
        crate::wasm_exec::VerbKind::Action,
        crate::policy::Policy::default_for("anonymous"),
    );
    gspec.granted_compose = true;
    gspec.allowed_calls = ["target:run".to_string()].into_iter().collect();
    exec.register_native_verb("caller:go", gspec, good);
    // Does NOT declare the call → `not-declared`.
    let bad: crate::wasm_exec::NativeHandler =
        std::sync::Arc::new(|ctx: &mut crate::wasm_exec::NativeCtx| {
            let code = ctx.compose("target:run", Vec::new()).err().map(|e| e.code).unwrap_or_default();
            Ok(serde_json::to_vec(&serde_json::json!({ "code": code })).unwrap_or_default())
        });
    let mut bspec = crate::wasm_exec::NativeVerbSpec::new(
        crate::wasm_exec::VerbKind::Action,
        crate::policy::Policy::default_for("anonymous"),
    );
    bspec.granted_compose = true;
    exec.register_native_verb("bad:go", bspec, bad);

    let anon = crate::auth::Principal::anonymous();
    let ran = exec
        .invoke("caller:go", Some(crate::wasm_exec::VerbKind::Action), &anon, Vec::new())
        .expect("ok");
    assert_eq!(ran, b"ran");
    let out = exec
        .invoke("bad:go", Some(crate::wasm_exec::VerbKind::Action), &anon, Vec::new())
        .expect("ok");
    let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v["code"], "not-declared");
}

// ---- ADR-0083 half 1: the `Restact-Read-Set`(`-Coarse`) response headers -------

/// The read-set header (exact list), lowercased per `HeaderMap`'s case-insensitive
/// storage; `None` if absent.
fn read_set_header(h: &HeaderMap) -> Option<String> {
    h.get("restact-read-set").map(|v| v.to_str().unwrap().to_string())
}

/// The coarse (overflow) read-set header; `None` if absent.
fn read_set_coarse_header(h: &HeaderMap) -> Option<String> {
    h.get("restact-read-set-coarse").map(|v| v.to_str().unwrap().to_string())
}

/// A native FUNCTION verb whose handler is the given closure, registered at `route`
/// with the object-data capability granted and `produces` set as requested. Building
/// block for the read-set tests below — a native verb lets a test drive the EXACT
/// `object` capability calls it wants without a wasm/JS build.
fn register_probe(
    exec: &WasmtimeExecutor,
    route: &str,
    policy: crate::policy::Policy,
    runs_as_owner: bool,
    produces: Option<&str>,
    handler: crate::wasm_exec::NativeHandler,
) {
    let mut spec = crate::wasm_exec::NativeVerbSpec::new(crate::wasm_exec::VerbKind::Function, policy);
    spec.granted_data = true;
    spec.runs_as_owner = runs_as_owner;
    spec.produces = produces.map(str::to_string);
    exec.register_native_verb(route, spec, handler);
}

#[tokio::test]
async fn read_set_header_present_on_ui_json_and_absent_otherwise() {
    // The header is gated on the RESPONSE content type, not on whether the
    // invocation read objects: two verbs make the SAME reads, one declares
    // `produces=ui+json`, the other doesn't, and only the first gets a header.
    use crate::store::Store;
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    for p in ["pub/1", "pub/2"] {
        let mut attrs = std::collections::BTreeMap::new();
        attrs.insert("k".to_string(), "v".to_string());
        store.put_attrs(p, &attrs).unwrap();
    }
    let exec = WasmtimeExecutor::new(store).expect("build executor");
    let read_both: crate::wasm_exec::NativeHandler = std::sync::Arc::new(|ctx| {
        let _ = ctx.get_at("pub/1", "k");
        let _ = ctx.get_at("pub/2", "k");
        Ok(b"{}".to_vec())
    });
    register_probe(
        &exec,
        "probe:view",
        crate::policy::Policy::default_for("anonymous"),
        false,
        Some(crate::discovery::PRESENTATION_MEDIA_TYPE),
        read_both.clone(),
    );
    register_probe(
        &exec,
        "probe:plain",
        crate::policy::Policy::default_for("anonymous"),
        false,
        None,
        read_both,
    );
    let st = mk_state(Arc::new(exec), None, Default::default());

    let (s, h, _) = send(
        &st,
        Request::builder().method("GET").uri("/v1/probe:view").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        read_set_header(&h).as_deref(),
        Some("pub/1, pub/2"),
        "ui+json response carries the exact, sorted read-set"
    );
    assert!(read_set_coarse_header(&h).is_none(), "under bounds: no coarse header");

    let (s, h, _) = send(
        &st,
        Request::builder().method("GET").uri("/v1/probe:plain").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        read_set_header(&h).is_none() && read_set_coarse_header(&h).is_none(),
        "same reads, but a non-ui+json response never carries a read-set header"
    );
}

#[tokio::test]
async fn read_set_header_absent_when_nothing_was_read() {
    // A ui+json verb that never touches the object capability: the header grammar
    // (`<path>[, <path>]*`) has no empty form, so the pinned rule is ABSENT, never
    // a valueless header.
    let store: Arc<dyn crate::store::Store> = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("build executor");
    let no_reads: crate::wasm_exec::NativeHandler = std::sync::Arc::new(|_ctx| Ok(b"{}".to_vec()));
    register_probe(
        &exec,
        "probe:empty",
        crate::policy::Policy::default_for("anonymous"),
        false,
        Some(crate::discovery::PRESENTATION_MEDIA_TYPE),
        no_reads,
    );
    let st = mk_state(Arc::new(exec), None, Default::default());
    let (s, h) = get_headers(&st, "/v1/probe:empty").await;
    assert_eq!(s, StatusCode::OK);
    assert!(read_set_header(&h).is_none());
    assert!(read_set_coarse_header(&h).is_none());
}

/// GET returning `(status, headers)`, body discarded — a header-focused sibling of
/// `get()`.
async fn get_headers(state: &Arc<AppState>, uri: &str) -> (StatusCode, HeaderMap) {
    let req = Request::builder().method("GET").uri(uri).body(Body::empty()).unwrap();
    let (s, h, _) = send(state, req).await;
    (s, h)
}

#[tokio::test]
async fn read_set_disclosure_filter_hides_a_runs_as_owner_read_from_a_non_owner_requester() {
    // ADR-0083's whole reason for the filter: a `runs_as=owner` view reads an
    // owner-only object under the OWNER's authority (so the read succeeds), but the
    // header must reflect what the REQUESTING principal — not the switched runtime
    // principal — could read directly. A non-owner requester sees only the public
    // path; the owner, invoking the SAME verb, sees both.
    use crate::store::Store;
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let mut pub_o = std::collections::BTreeMap::new();
    pub_o.insert("k".to_string(), "v".to_string());
    store.put_attrs("pub/x", &pub_o).unwrap();
    let mut sec = std::collections::BTreeMap::new();
    sec.insert("$owner".to_string(), "alice".to_string());
    sec.insert("$policy".to_string(), r#"{"read":["sub:alice"]}"#.to_string());
    sec.insert("k".to_string(), "v".to_string());
    store.put_attrs("sec/y", &sec).unwrap();

    let exec = WasmtimeExecutor::new(store).expect("build executor");
    let read_both: crate::wasm_exec::NativeHandler = std::sync::Arc::new(|ctx| {
        let _ = ctx.get_at("pub/x", "k");
        let _ = ctx.get_at("sec/y", "k");
        Ok(b"{}".to_vec())
    });
    // Owned by alice, `runs_as=owner`, but PUBLICLY executable (default policy) so
    // bob may invoke it too — mirroring a real view verb any workspace member runs.
    register_probe(
        &exec,
        "mix:probe",
        crate::policy::Policy::default_for("alice"),
        true,
        Some(crate::discovery::PRESENTATION_MEDIA_TYPE),
        read_both,
    );
    let st = mk_state(Arc::new(exec), Some(TEST_SECRET.to_vec()), Default::default());
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);

    let (s, h) = get_headers_as(&st, "/v1/mix:probe", &bob).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        read_set_header(&h).as_deref(),
        Some("pub/x"),
        "bob cannot read sec/y directly, even though the runs-as-owner invocation did: {h:?}"
    );

    let (s, h) = get_headers_as(&st, "/v1/mix:probe", &alice).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        read_set_header(&h).as_deref(),
        Some("pub/x, sec/y"),
        "alice (the owner) can read both directly: {h:?}"
    );
}

/// GET with a bearer token, returning `(status, headers)`.
async fn get_headers_as(state: &Arc<AppState>, uri: &str, token: &str) -> (StatusCode, HeaderMap) {
    let req = Request::builder()
        .method("GET")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let (s, h, _) = send(state, req).await;
    (s, h)
}

#[tokio::test]
async fn read_set_exact_list_under_the_verb_object_query_fast_path() {
    // ADR-0071's `object.query` binding is a DISTINCT code path from `get-at` (a
    // whole different function on `ExecCtx`) — ADR-0083 explicitly calls out that it
    // MUST be covered too. Three rows, well under the 32-path bound: the exact list.
    use crate::store::Store;
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    for p in ["t/1", "t/2", "t/3"] {
        let mut attrs = std::collections::BTreeMap::new();
        attrs.insert("k".to_string(), "v".to_string());
        store.put_attrs(p, &attrs).unwrap();
    }
    let exec = WasmtimeExecutor::new(store).expect("build executor");
    let query_probe: crate::wasm_exec::NativeHandler = std::sync::Arc::new(|ctx| {
        let (rows, _) = ctx.query("t/", None, false, None, 100, None)?;
        Ok(serde_json::to_vec(&rows.len()).unwrap_or_default())
    });
    register_probe(
        &exec,
        "tquery:probe",
        crate::policy::Policy::default_for("anonymous"),
        false,
        Some(crate::discovery::PRESENTATION_MEDIA_TYPE),
        query_probe,
    );
    let st = mk_state(Arc::new(exec), None, Default::default());
    let (s, h) = get_headers(&st, "/v1/tquery:probe").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(read_set_header(&h).as_deref(), Some("t/1, t/2, t/3"));
    assert!(read_set_coarse_header(&h).is_none());
}

#[tokio::test]
async fn read_set_overflow_coarsens_to_the_deepest_common_ancestor() {
    // Ordering is load-bearing (ADR-0083): the coarse ancestor is computed over the
    // FILTERED set, never the raw one. Seed 40 public rows (> the 32-path bound)
    // under one prefix via `object.query` — the fast path this MUST also cover.
    use crate::store::Store;
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    for i in 0..40 {
        let mut attrs = std::collections::BTreeMap::new();
        attrs.insert("k".to_string(), "v".to_string());
        store.put_attrs(&format!("bulk/o{i}"), &attrs).unwrap();
    }
    let exec = WasmtimeExecutor::new(store).expect("build executor");
    let query_probe: crate::wasm_exec::NativeHandler = std::sync::Arc::new(|ctx| {
        let (rows, _) = ctx.query("bulk/", None, false, None, 100, None)?;
        Ok(serde_json::to_vec(&rows.len()).unwrap_or_default())
    });
    register_probe(
        &exec,
        "bulk:probe",
        crate::policy::Policy::default_for("anonymous"),
        false,
        Some(crate::discovery::PRESENTATION_MEDIA_TYPE),
        query_probe,
    );
    let st = mk_state(Arc::new(exec), None, Default::default());
    let (s, h) = get_headers(&st, "/v1/bulk:probe").await;
    assert_eq!(s, StatusCode::OK);
    assert!(read_set_header(&h).is_none(), "40 paths overflow the 32-path bound");
    assert_eq!(read_set_coarse_header(&h).as_deref(), Some("bulk"));
}

#[test]
fn query_scan_cap_returns_short_pages_with_continuation_cursor() {
    // Review Perf-C1 (DoS): the candidate-scan cap bounds per-request work. With a small
    // cap and a page limit larger than the data, each call returns a SHORT page plus a
    // continuation cursor (not a silent "done"), and paginating to exhaustion still yields
    // every object exactly once.
    use crate::store::Store;
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    for i in 0..5 {
        let mut a = std::collections::BTreeMap::new();
        a.insert("n".to_string(), i.to_string()); // undeclared → public-read
        store.put_attrs(&format!("scan/{i}"), &a).unwrap();
    }
    let exec = WasmtimeExecutor::new(store).expect("build");
    let anon = crate::auth::Principal::anonymous();

    let mut seen = Vec::new();
    let mut token: Option<String> = None;
    let mut pages = 0;
    loop {
        // limit=100 (> the 5 objects), cap=2 candidates examined per call.
        let (rows, next) = exec
            .query_objects_capped("scan/", None, false, None, 100, token.as_deref(), &anon, 2)
            .expect("a token this executor issued is accepted");
        pages += 1;
        assert!(rows.len() <= 2, "the scan cap should bound each page to <= max_scan");
        for r in &rows {
            seen.push(r.path.clone());
        }
        match next {
            Some(t) => token = Some(t),
            None => break,
        }
        assert!(pages < 20, "pagination should terminate");
    }
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), 5, "every object returned exactly once across capped pages");
    assert_eq!(seen[0], "scan/0");
    assert!(pages >= 3, "a cap of 2 over 5 objects forces multiple short pages");
}

/// RED (#458): the scan cap counts every row the store hands back, including the
/// host-reserved `@shared/*` rows that are not addressable. Today those `continue`
/// before the cap check, so a prefix scan over a store holding many of them walks the
/// whole reserved range for free: a cap of 5 over 30 reserved rows returns the 3
/// addressable rows behind them in one call. A correct cap is spent on the reserved
/// rows, returns a short (here empty) page with a continuation cursor, and pagination
/// still reaches every addressable object exactly once.
#[test]
fn query_scan_cap_counts_non_addressable_rows() {
    use crate::store::Store;
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    for i in 0..30 {
        let mut a = std::collections::BTreeMap::new();
        a.insert("n".to_string(), i.to_string());
        store.put_attrs(&format!("@shared/def{i:02}"), &a).unwrap();
    }
    for i in 0..3 {
        let mut a = std::collections::BTreeMap::new();
        a.insert("n".to_string(), i.to_string());
        store.put_attrs(&format!("zobj/{i}"), &a).unwrap();
    }
    let exec = WasmtimeExecutor::new(store).expect("build");
    let anon = crate::auth::Principal::anonymous();

    let (rows, next) = exec
        .query_objects_capped("", None, false, None, 100, None, &anon, 5)
        .expect("first page");
    assert!(
        rows.is_empty(),
        "the 5-row cap is spent on the reserved @shared rows ahead of the addressable ones; got {:?}",
        rows.iter().map(|r| r.path.clone()).collect::<Vec<_>>()
    );
    assert!(next.is_some(), "a cap hit before the data is exhausted must hand back a continuation cursor");

    let mut seen = Vec::new();
    let mut token: Option<String> = None;
    let mut pages = 0;
    loop {
        let (rows, next) = exec
            .query_objects_capped("", None, false, None, 100, token.as_deref(), &anon, 5)
            .expect("a token this executor issued is accepted");
        pages += 1;
        seen.extend(rows.iter().map(|r| r.path.clone()));
        match next {
            Some(t) => token = Some(t),
            None => break,
        }
        assert!(pages < 40, "pagination should terminate");
    }
    seen.sort();
    assert_eq!(seen, vec!["zobj/0", "zobj/1", "zobj/2"], "every addressable object exactly once");
    assert!(pages >= 7, "33 examined rows at a cap of 5 take at least 7 pages, got {pages}");
}

#[test]
fn query_scan_cap_progresses_over_unreadable_rows_with_sealed_tokens() {
    // restact#291 item 4: the scan still resumes after the last row it EXAMINED, so a
    // capped scan over rows the caller cannot read keeps progressing, though the
    // position is no longer visible. 25 alice-only rows, then one public row, read by
    // bob with a cap of 10: empty pages that each carry a token until the public row
    // appears exactly once.
    use crate::store::Store;
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    for i in 0..25 {
        let mut a = std::collections::BTreeMap::new();
        a.insert("$owner".to_string(), "alice".to_string());
        a.insert("$policy".to_string(), r#"{"read":["owner"]}"#.to_string());
        a.insert("n".to_string(), "x".to_string());
        store.put_attrs(&format!("prog/{i:02}"), &a).unwrap();
    }
    let mut a = std::collections::BTreeMap::new();
    a.insert("$owner".to_string(), "alice".to_string());
    a.insert("$policy".to_string(), r#"{"read":["public"]}"#.to_string());
    a.insert("n".to_string(), "pub".to_string());
    store.put_attrs("prog/99-public", &a).unwrap();
    let exec = WasmtimeExecutor::new(store).expect("build");
    let bob = crate::auth::Principal {
        subject: Some("bob".into()),
        ..Default::default()
    };

    let mut found = Vec::new();
    let mut token: Option<String> = None;
    let mut calls = 0;
    loop {
        let (rows, next) = exec
            .query_objects_capped("prog/", None, false, None, 50, token.as_deref(), &bob, 10)
            .expect("an issued token is accepted");
        calls += 1;
        found.extend(rows.iter().map(|r| r.path.clone()));
        match next {
            Some(t) => {
                if rows.is_empty() {
                    assert!(!t.is_empty(), "an empty capped page still carries a token");
                }
                token = Some(t);
            }
            None => break,
        }
        assert!(calls <= 4, "the walk must end in at most 4 calls, still going at {calls}");
    }
    assert_eq!(found, vec!["prog/99-public".to_string()], "the public row exactly once");
}

#[tokio::test]
async fn custom_routes_map_results_skip_bad_methods_and_catch_panics() {
    // ADR-0052 Phase 2 register_route: a returned Err(RouteError) → an RFC 9457 problem;
    // a panicking handler → 500 (not a poisoned process); a method axum can't dispatch
    // (CONNECT) is skipped at registration, never silently mounted as GET (review B1).
    let st = fresh_state();
    let mut builder = crate::HostBuilder::new()
        .register_route(
            "GET",
            "/probe/ok",
            std::sync::Arc::new(|_rc: crate::RouteContext| {
                Ok(crate::RouteResponse::json(b"{\"ok\":true}".to_vec()))
            }),
        )
        .register_route(
            "GET",
            "/probe/err",
            std::sync::Arc::new(|_rc: crate::RouteContext| {
                Err(crate::RouteError::new(418, "teapot"))
            }),
        )
        .register_route(
            "GET",
            "/probe/panic",
            std::sync::Arc::new(|_rc: crate::RouteContext| panic!("boom in a handler")),
        )
        // PROPFIND is a valid HTTP method token but has NO axum MethodFilter, so it can't
        // be dispatched — it must be skipped at registration, not downgraded to GET.
        .register_route(
            "PROPFIND",
            "/probe/propfind",
            std::sync::Arc::new(|_rc: crate::RouteContext| {
                Ok(crate::RouteResponse::status(200, "unreachable"))
            }),
        );
    let routes = builder.take_routes();
    assert_eq!(routes.len(), 3, "the PROPFIND route must be skipped at registration");
    let app = crate::build_router(st, routes);

    async fn one(app: axum::Router, path: &str) -> (StatusCode, Vec<u8>) {
        let req = Request::builder().method("GET").uri(path).body(Body::empty()).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap().to_vec();
        (status, body)
    }

    let (s, b) = one(app.clone(), "/probe/ok").await;
    assert_eq!(s, StatusCode::OK);
    assert!(String::from_utf8_lossy(&b).contains("\"ok\":true"));

    let (s, b) = one(app.clone(), "/probe/err").await;
    assert_eq!(s, StatusCode::IM_A_TEAPOT);
    assert!(String::from_utf8_lossy(&b).contains("teapot"), "Err maps to a problem body");

    let (s, _) = one(app.clone(), "/probe/panic").await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR, "a panicking handler → 500");

    let (s, _) = one(app.clone(), "/probe/propfind").await;
    assert_eq!(s, StatusCode::NOT_FOUND, "the skipped PROPFIND route was never mounted");
}

// ═════════════════════════════════════════════════════════════════════════
// ADR-0106 — "the built-in static site is off by default": GREEN, pinning
// the implemented D1-D7 behavior.
//
// `HostBuilder::with_builtin_site()`/`builtin_site()` and the internal
// `build_router_with(state, custom_routes, builtin_site)` (lib.rs, next to
// `build_router`) implement the switch: `build_router_with` mounts the site
// only when `builtin_site` is `true` — see its doc comment in lib.rs.
// Consequently:
//   - tests that assert the site-off default pin that a fresh host mounts
//     neither the site nor `repo_doc`;
//   - a test whose two arms (`false`/`true`) are structurally identical
//     (there is exactly one router shape for the case under test) pins an
//     invariant (protocol parity, the shared 404 shape) that holds in both
//     modes.
// Each test below states which case it is.
// ═════════════════════════════════════════════════════════════════════════

/// Point CWD at the repo root — the SAME target `site.rs`'s
/// `repo_doc_serves_safelisted_files_and_listings_rejects_escapes` test
/// uses (this crate's one other CWD-mutating test), so a race between the
/// two (or between two of the tests below) is an idempotent overwrite to
/// the identical path, never a destructive one. `repo_doc` resolves
/// relative to the process CWD, so any test that reaches it (directly or
/// via the unmatched-path fallback) needs this.
fn adr0106_set_cwd_to_repo_root() {
    std::env::set_current_dir(repo_root()).expect("set cwd to repo root for repo_doc");
}

async fn adr0106_send(app: axum::Router, method: &str, path: &str) -> (StatusCode, HeaderMap, Vec<u8>) {
    let req = Request::builder().method(method).uri(path).body(Body::empty()).unwrap();
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap().to_vec();
    (status, headers, body)
}

/// The `detail` field of a `problem+json` body, or `""` if the body isn't one.
fn adr0106_detail(body: &[u8]) -> String {
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("detail").and_then(|d| d.as_str()).map(str::to_string))
        .unwrap_or_default()
}

fn adr0106_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// D3's exact 20 `GET` routes — the 10 pages, a concrete `/uses/{name}`
/// (`mud.html`, a real file under `site/uses/`), the 3 assets, and the 6
/// example sources.
const ADR0106_SITE_PATHS: &[&str] = &[
    "/",
    "/index.html",
    "/playground.html",
    "/why.html",
    "/concepts.html",
    "/demos.html",
    "/docs.html",
    "/use-cases.html",
    "/history.html",
    "/reference.html",
    "/uses/mud.html",
    "/style.css",
    "/play.js",
    "/reference.js",
    "/examples/hello.js",
    "/examples/whoami.js",
    "/examples/counter.js",
    "/examples/hello.py",
    "/examples/whoami.py",
    "/examples/counter.py",
];

/// Step 0 — a characterization pin against a fixed request list, recording
/// status/Content-Type/body-digest. Already calls `with_builtin_site()`'s
/// stand-in (`build_router_with(..., true)`) directly, so once the
/// implementer gives `build_router_with` its real D7 body this stays green
/// with NO further edit — these assertions must never need editing (the ADR
/// text: "The flip then points the same test at `with_builtin_site()`
/// without editing its expectations").
#[tokio::test]
async fn adr0106_step0_todays_builtin_site_router_characterization_pin() {
    adr0106_set_cwd_to_repo_root();
    let requests: &[(&str, &str)] = &[
        ("GET", "/"),
        ("GET", "/playground.html"),
        ("GET", "/uses/mud.html"),
        ("GET", "/style.css"),
        ("GET", "/examples/hello.js"),
        ("HEAD", "/"),
        ("GET", "/wit/world.wit"),
        ("GET", "/openapi"),
        ("GET", "/src/main.rs"),
        ("POST", "/index.html"),
    ];
    let mut pins: Vec<(StatusCode, Option<String>, String)> = Vec::new();
    for (method, path) in requests {
        let st = fresh_state();
        let app = crate::build_router_with(st, Vec::new(), true);
        let (status, headers, body) = adr0106_send(app, method, path).await;
        let ctype = headers.get(header::CONTENT_TYPE).map(|v| v.to_str().unwrap().to_string());
        pins.push((status, ctype, adr0106_hex(&body)));
    }

    assert_eq!(pins[0].0, StatusCode::OK, "GET /");
    assert_eq!(pins[0].1.as_deref(), Some("text/html; charset=utf-8"), "GET / content-type");
    assert_eq!(pins[1].0, StatusCode::OK, "GET /playground.html");
    assert_eq!(pins[2].0, StatusCode::OK, "GET /uses/mud.html");
    assert_eq!(pins[3].0, StatusCode::OK, "GET /style.css");
    assert_eq!(pins[3].1.as_deref(), Some("text/css; charset=utf-8"), "GET /style.css content-type");
    assert_eq!(pins[4].0, StatusCode::OK, "GET /examples/hello.js");
    assert_eq!(pins[5].0, StatusCode::OK, "HEAD /");
    assert_eq!(pins[6].0, StatusCode::OK, "GET /wit/world.wit");
    assert_eq!(pins[6].1.as_deref(), Some("text/plain; charset=utf-8"), "GET /wit/world.wit content-type");
    assert_eq!(pins[7].0, StatusCode::OK, "GET /openapi (directory listing)");
    assert_eq!(pins[7].1.as_deref(), Some("text/html; charset=utf-8"), "GET /openapi content-type");
    assert_eq!(pins[8].0, StatusCode::NOT_FOUND, "GET /src/main.rs — refused by repo_doc");
    assert_eq!(pins[9].0, StatusCode::METHOD_NOT_ALLOWED, "POST /index.html");

    // Cheap self-check that the digests read real, distinct content rather
    // than a constant.
    assert_ne!(pins[0].2, pins[1].2, "/ and /playground.html must not be byte-identical");
}

/// Step 1 — a fresh `HostBuilder` defaults to the site OFF.
/// Pins that `GET /` 404s by default rather than serving the site.
#[tokio::test]
async fn adr0106_default_builder_has_no_site_get_slash_404s() {
    for builder in [crate::HostBuilder::new(), crate::HostBuilder::default()] {
        let on = builder.builtin_site();
        assert!(!on, "a fresh HostBuilder must default to the site OFF (this already holds: D1's derive)");
        let st = fresh_state();
        let app = crate::build_router_with(st, Vec::new(), on);
        let (status, _headers, body) = adr0106_send(app, "GET", "/").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "GET / must 404 by default (ADR-0106 D1/D4)");
        assert_eq!(adr0106_detail(&body), "no resource at /");
    }
}

/// Step 2 — every one of D3's 20 site paths 404s by default, with a paired
/// control proving the table names real routes.
#[tokio::test]
async fn adr0106_every_site_path_404s_by_default_site_on_answers_via_handler() {
    for path in ADR0106_SITE_PATHS {
        let st = fresh_state();
        let app = crate::build_router_with(st, Vec::new(), false);
        let (status, _headers, body) = adr0106_send(app, "GET", path).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path} must 404 by default");
        assert_eq!(adr0106_detail(&body), format!("no resource at {path}"), "{path}'s 404 detail");
    }

    // Paired control: the SAME 20 paths, site on, are answered by the site
    // handler — 200, or the handler's OWN refusal detail, never the shared
    // "no resource at …" shape.
    for path in ADR0106_SITE_PATHS {
        let st = fresh_state();
        let app = crate::build_router_with(st, Vec::new(), true);
        let (status, _headers, body) = adr0106_send(app, "GET", path).await;
        let detail = adr0106_detail(&body);
        assert!(
            status == StatusCode::OK || !detail.starts_with("no resource at"),
            "{path} with the site on must be answered by the site handler, not the shared \
             fallback shape; got {status} {detail:?}"
        );
    }
}

/// Step 3 - no repo-doc disclosure by default, with a positive control
/// (a fixture tree of `<dir>/README.md` files, never the live repo's prose)
/// proving the fixture CAN disclose.
#[tokio::test]
async fn adr0106_no_repo_doc_disclosure_by_default_site_on_discloses() {
    const SAFE_DIRS: &[&str] = &["spec/decisions", "openapi", "examples", "conformance", "wit", "docs"];
    let tree = tempfile::tempdir().expect("fixture repo tree");
    for dir in SAFE_DIRS {
        std::fs::create_dir_all(tree.path().join(dir)).unwrap();
        std::fs::write(
            tree.path().join(dir).join("README.md"),
            format!("# Fixture {dir} marker\n\nBody text for {dir}.\n"),
        )
        .unwrap();
    }
    for dir in SAFE_DIRS {
        let real = std::fs::read_to_string(tree.path().join(dir).join("README.md")).unwrap();
        let fingerprint = real
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or_else(|| panic!("{dir}/README.md has no non-blank line"))
            .to_string();

        let st = fresh_state();
        let app = crate::build_router_rooted(st, Vec::new(), false, false, Some(tree.path().to_path_buf()));
        let (status, _h, body) = adr0106_send(app, "GET", &format!("/{dir}/README.md")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "/{dir}/README.md must 404 by default");
        assert!(
            !String::from_utf8_lossy(&body).contains(&fingerprint),
            "/{dir}/README.md's content must never appear in the default 404 body"
        );

        let st2 = fresh_state();
        let app2 = crate::build_router_rooted(st2, Vec::new(), false, false, Some(tree.path().to_path_buf()));
        let (status2, _h2, body2) = adr0106_send(app2, "GET", &format!("/{dir}")).await;
        assert_eq!(status2, StatusCode::NOT_FOUND, "/{dir} listing must 404 by default");
        assert!(
            !String::from_utf8_lossy(&body2).contains("README.md"),
            "/{dir}'s listing must not name README.md by default"
        );

        // Positive control: with the site on, the same fixture DOES disclose.
        let st3 = fresh_state();
        let app3 = crate::build_router_rooted(st3, Vec::new(), true, false, Some(tree.path().to_path_buf()));
        let (status3, _h3, body3) = adr0106_send(app3, "GET", &format!("/{dir}/README.md")).await;
        assert_eq!(status3, StatusCode::OK, "/{dir}/README.md must be served with the site on (fixture check)");
        assert!(
            String::from_utf8_lossy(&body3).contains(&fingerprint),
            "positive control: real content must appear with the site on"
        );
    }
}

/// Step 4 (main arm) — `register_route("GET", "/")` on a default builder
/// must build without panicking and serve the embedder's own body.
/// `/` is free by default (the site is off), so an embedder's own `GET /`
/// route builds cleanly instead of colliding with axum's own "Overlapping
/// method route" panic.
#[tokio::test]
async fn adr0106_get_slash_is_free_by_default() {
    let mut builder = crate::HostBuilder::new().register_route(
        "GET",
        "/",
        std::sync::Arc::new(|_rc: crate::RouteContext| {
            Ok(crate::RouteResponse::json(b"{\"embedder\":true}".to_vec()))
        }),
    );
    let on = builder.builtin_site();
    let routes = builder.take_routes();
    let st = fresh_state();
    let app = crate::build_router_with(st, routes, on);
    let (status, _h, body) = adr0106_send(app, "GET", "/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(String::from_utf8_lossy(&body).contains("\"embedder\":true"));
}

/// Step 4 (paired control) — the SAME registration, with the site
/// explicitly on, still panics — proving the main-arm test above reaches
/// axum's real collision panic rather than something else. Passes now
/// (this is already true today).
#[test]
#[should_panic(expected = "Overlapping method route")]
fn adr0106_get_slash_still_panics_with_the_site_on() {
    let mut builder = crate::HostBuilder::new().with_builtin_site().register_route(
        "GET",
        "/",
        std::sync::Arc::new(|_rc: crate::RouteContext| {
            Ok(crate::RouteResponse::json(b"{\"embedder\":true}".to_vec()))
        }),
    );
    let on = builder.builtin_site();
    let routes = builder.take_routes();
    let st = fresh_state();
    let _ = crate::build_router_with(st, routes, on);
}

/// Step 5 — 404 shape identity between modes, expressed as a DIRECT
/// response comparison (never hand-copied JSON), for a path outside
/// `repo_doc`'s safelist. D4's `detail` echoes the request path, so a
/// byte-for-byte match is only achievable — and only meaningful — for the
/// SAME literal path compared ACROSS modes; this includes the ADR's own
/// illustrative path (`/src/main.rs`, D4's "e.g." example of a repo_doc
/// refusal) as one of the two paths checked. Passes now (both modes are
/// literally the same router under the stub); must stay true once D4's
/// shared `site::not_found` lands.
#[tokio::test]
async fn adr0106_404_shape_identity_between_modes_for_the_same_path() {
    adr0106_set_cwd_to_repo_root();
    for path in ["/nope", "/src/main.rs"] {
        let st_default = fresh_state();
        let app_default = crate::build_router_with(st_default, Vec::new(), false);
        let (status_d, headers_d, body_d) = adr0106_send(app_default, "GET", path).await;

        let st_site = fresh_state();
        let app_site = crate::build_router_with(st_site, Vec::new(), true);
        let (status_s, headers_s, body_s) = adr0106_send(app_site, "GET", path).await;

        assert_eq!(status_d, status_s, "{path}: status must match between modes");
        assert_eq!(
            headers_d.get(header::CONTENT_TYPE),
            headers_s.get(header::CONTENT_TYPE),
            "{path}: Content-Type must match between modes"
        );
        assert_eq!(body_d, body_s, "{path}: body bytes must match between modes");
    }
}

/// Step 6 / D5 — the protocol routes are unaffected by the switch: status +
/// Content-Type match pairwise between modes, for every route D5 lists.
/// Passes now (both modes are the same router under the stub); must stay
/// true once the switch actually does something.
#[tokio::test]
async fn adr0106_protocol_routes_unchanged_between_modes() {
    const ROUTES: &[(&str, &str)] = &[
        ("GET", "/healthz"),
        ("GET", "/readyz"),
        ("GET", "/.well-known/restact"),
        ("GET", "/openapi.json"),
        ("GET", "/v1"),
        ("OPTIONS", "/v1"),
        ("GET", "/v1/modules"),
        ("GET", "/v1/some-object"),
        ("GET", "/v1/schedules"),
        ("GET", "/v1/subscriptions"),
        ("GET", "/operations"),
        ("GET", "/admin/reset"),
        ("GET", "/admin/checkpoint"),
    ];
    for (method, path) in ROUTES {
        let st_default = fresh_state();
        let app_default = crate::build_router_with(st_default, Vec::new(), false);
        let (status_d, headers_d, _) = adr0106_send(app_default, method, path).await;

        let st_site = fresh_state();
        let app_site = crate::build_router_with(st_site, Vec::new(), true);
        let (status_s, headers_s, _) = adr0106_send(app_site, method, path).await;

        assert_eq!(status_d, status_s, "{method} {path}: status must match between modes");
        assert_eq!(
            headers_d.get(header::CONTENT_TYPE),
            headers_s.get(header::CONTENT_TYPE),
            "{method} {path}: Content-Type must match between modes"
        );
    }
}

/// Step 8 — methods. On a default router with NO embedder `/`, `POST /` is
/// 404 (no route matches at all, so there's no 405 to give — the site's
/// GET-only `/` no longer exists). With an embedder's `GET /`, `POST /` is
/// 405, like any other custom route.
#[tokio::test]
async fn adr0106_methods_post_slash_404_by_default_405_with_embedder() {
    let st = fresh_state();
    let app = crate::build_router_with(st, Vec::new(), false);
    let (status, _h, _b) = adr0106_send(app, "POST", "/").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "POST / with no site and no embedder / must 404, not 405");

    let mut builder = crate::HostBuilder::new().register_route(
        "GET",
        "/",
        std::sync::Arc::new(|_rc: crate::RouteContext| Ok(crate::RouteResponse::json(b"{}".to_vec()))),
    );
    let on = builder.builtin_site();
    let routes = builder.take_routes();
    let st2 = fresh_state();
    let app2 = crate::build_router_with(st2, routes, on);
    let (status2, _h2, _b2) = adr0106_send(app2, "POST", "/").await;
    assert_eq!(status2, StatusCode::METHOD_NOT_ALLOWED, "POST / with an embedder GET / must be 405");
}

#[test]
fn native_action_writes_object_data_and_persists() {
    // A native ACTION granted `object` writes via `set`; the buffered write merges on
    // success and is visible to a subsequent data-plane read.
    let store: Arc<dyn crate::store::Store> = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("build");
    let handler: crate::wasm_exec::NativeHandler =
        std::sync::Arc::new(|ctx: &mut crate::wasm_exec::NativeCtx| {
            ctx.set("count", "7")?;
            Ok(b"ok".to_vec())
        });
    let mut spec = crate::wasm_exec::NativeVerbSpec::new(
        crate::wasm_exec::VerbKind::Action,
        crate::policy::Policy::default_for("anonymous"),
    );
    spec.granted_data = true;
    exec.register_native_verb("ctr/{id}:bump", spec, handler);
    let anon = crate::auth::Principal::anonymous();
    exec.invoke("ctr/1:bump", Some(crate::wasm_exec::VerbKind::Action), &anon, Vec::new())
        .expect("ok");
    let attrs = exec.object_get("ctr/1", &anon).expect("object persisted");
    assert_eq!(attrs.get("count").map(String::as_str), Some("7"));
}

#[test]
fn binary_object_value_honors_read_and_write_policy() {
    // The binary data plane is gated by the object-level `$policy` exactly as the JSON
    // data plane: a non-owner is read-denied and write-denied.
    use crate::store::Store;
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let mut seed = std::collections::BTreeMap::new();
    seed.insert("$owner".to_string(), "alice".to_string());
    seed.insert("$policy".to_string(), r#"{"read":["sub:alice"]}"#.to_string());
    store.put_attrs("media/x", &seed).unwrap();
    let exec = WasmtimeExecutor::new(store).expect("build");

    let png = b"\x89PNGdata".to_vec();
    exec.object_put_blob("media/x", &subj("alice"), "image/png", png.clone())
        .expect("owner write ok");
    assert!(exec.object_get_blob("media/x", &subj("alice")).is_some());
    assert!(exec.object_get_blob("media/x", &subj("bob")).is_none(), "read-denied");
    assert!(
        matches!(
            exec.object_put_blob("media/x", &subj("bob"), "image/png", vec![1, 2, 3]),
            Err(crate::wasm_exec::InvokeError::Forbidden(_))
        ),
        "write-denied"
    );
}

#[tokio::test]
async fn binary_get_hardens_against_stored_xss() {
    // Review Sec-H1 (stored XSS): a blob's bytes + Content-Type are CALLER-controlled and
    // served on the host's own origin. A served HTML/SVG blob must carry the restrictive
    // CSP (like the verb output path) AND be forced to download, so injected markup can't
    // execute same-origin. An image still renders inline (CSP, but no attachment).
    let st = fresh_state();

    let put = Request::builder()
        .method("PUT")
        .uri("/v1/pwn")
        .header(header::CONTENT_TYPE, "text/html")
        .body(Body::from("<script>steal()</script>"))
        .unwrap();
    let (s, _, _) = send(&st, put).await;
    assert_eq!(s, StatusCode::NO_CONTENT);

    let req = Request::builder().method("GET").uri("/v1/pwn").body(Body::empty()).unwrap();
    let (s, h, _) = send(&st, req).await;
    assert_eq!(s, StatusCode::OK);
    assert!(h.contains_key("content-security-policy"), "an HTML blob GET must set a CSP");
    assert_eq!(
        h.get("content-disposition").and_then(|v| v.to_str().ok()),
        Some("attachment"),
        "an HTML blob must be forced to download, not rendered inline same-origin",
    );

    let put = Request::builder()
        .method("PUT")
        .uri("/v1/avatar")
        .header(header::CONTENT_TYPE, "image/png")
        .body(Body::from(b"\x89PNGdata".to_vec()))
        .unwrap();
    let (s, _, _) = send(&st, put).await;
    assert_eq!(s, StatusCode::NO_CONTENT);

    let req = Request::builder().method("GET").uri("/v1/avatar").body(Body::empty()).unwrap();
    let (s, h, _) = send(&st, req).await;
    assert_eq!(s, StatusCode::OK);
    assert!(h.contains_key("content-security-policy"), "an image blob GET still sets a CSP");
    assert!(
        !h.contains_key("content-disposition"),
        "an image must render inline (no forced download)",
    );
}

#[tokio::test]
async fn activity_json_put_is_a_json_noun_not_a_blob() {
    // Review M6: a `+json` structured-suffix Content-Type (e.g. ActivityPub's
    // application/activity+json) is the JSON family — it must store as a queryable JSON
    // noun (property-merge), not as an opaque binary blob.
    let st = fresh_state();
    let put = Request::builder()
        .method("PUT")
        .uri("/v1/actor")
        .header(header::CONTENT_TYPE, "application/activity+json")
        .body(Body::from(r#"{"type":"Person","name":"Alice"}"#))
        .unwrap();
    let (s, _, _) = send(&st, put).await;
    assert_eq!(s, StatusCode::NO_CONTENT);

    // A plain GET returns the JSON representation (had it been stored as a blob, the GET
    // would serve opaque bytes with the `application/activity+json` Content-Type instead
    // of the merged JSON properties).
    let (s, b) = get(&st, "/v1/actor").await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        b.contains("\"type\"") && b.contains("Person"),
        "activity+json should be stored as JSON properties, got: {b}",
    );
}

#[tokio::test]
async fn object_capability_via_component() {
    let obj = require!(read_artifact(OBJ), "obj_probe.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=oc/{id}:probe&kind=action", &obj).await;

    // set/get persist per concrete instance.
    let (_, b) = post(&st, "/v1/oc/1:probe", b"set greeting hello").await;
    assert!(b.contains("ok"), "{b}");
    let (_, b) = post(&st, "/v1/oc/1:probe", b"get greeting").await;
    assert!(b.contains("hello"), "{b}");
    // A different instance is isolated.
    let (_, b) = post(&st, "/v1/oc/2:probe", b"get greeting").await;
    assert!(b.contains("<none>"), "{b}");
    // get-at reads another object's data.
    let (_, b) = post(&st, "/v1/oc/2:probe", b"getat oc/1 greeting").await;
    assert!(b.contains("hello"), "{b}");

    // object=deny withholds the capability → forbidden.
    deploy_demo(&st, "verb=ocdeny:probe&kind=action&object=deny", &obj).await;
    let (s, b) = post(&st, "/v1/ocdeny:probe", b"set k v").await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert!(b.contains("forbidden"), "{b}");
}

/// C2 — function purity. A `function` (GET) verb must not mutate observable state
/// M11 — a function's call-graph edges are rendered `function`-kind in discovery,
/// even to a not-yet-deployed callee (C2 guarantees a function only calls functions,
/// so the old default-`action` synthesis would have produced a schema-invalid
/// descriptor).
#[tokio::test]
async fn function_call_graph_edges_are_function_kind() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=fcg:caller&kind=function&calls=fcg:future", &demo).await;
    let (_, disc) = get(&st, "/.well-known/restact").await;
    let v: serde_json::Value = serde_json::from_str(&disc).unwrap();
    let entry = v["verbs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["route"] == "fcg:caller")
        .unwrap();
    let edge = entry["verb"]["callGraph"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["verb"] == "fcg:future")
        .unwrap();
    assert_eq!(
        edge["kind"], "function",
        "a function's edge is function-kind: {edge}"
    );
}

/// MIN-10 — `GET :verb/code` on a verb resolved from an ancestor (an INHERITED
/// definition) names the defining object via `Content-Location`.
#[tokio::test]
async fn inherited_code_read_names_defining_object() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state();
    // Defined on the pattern doc/{id}; a concrete doc/7 inherits it.
    deploy_demo(&st, "verb=doc/%7Bid%7D:probe&kind=action", &demo).await;
    let req = Request::builder()
        .method("GET")
        .uri("/v1/doc/7:probe/code")
        .header(header::ACCEPT, "application/wasm")
        .body(Body::empty())
        .unwrap();
    let (s, h, _) = send(&st, req).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        h.get(header::CONTENT_LOCATION)
            .and_then(|v| v.to_str().ok()),
        Some("/v1/doc/{id}:probe/code"),
        "inherited code names its defining object"
    );
}

/// MOD-C3 — a data-plane DELETE honors `If-Match`: a stale tag is `412`, the current
/// tag deletes. (Previously If-Match was silently ignored on DELETE.)
#[tokio::test]
async fn conditional_delete_honors_if_match() {
    let st = fresh_state();
    assert_eq!(
        send(&st, put_json("/v1/widget/1", br#"{"k":"v"}"#)).await.0,
        StatusCode::NO_CONTENT
    );
    // Stale If-Match → 412 (object not deleted).
    let req = Request::builder()
        .method("DELETE")
        .uri("/v1/widget/1")
        .header(header::IF_MATCH, "\"deadbeef\"")
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&st, req).await.0, StatusCode::PRECONDITION_FAILED);
    let mk_get = || {
        Request::builder()
            .method("GET")
            .uri("/v1/widget/1")
            .body(Body::empty())
            .unwrap()
    };
    assert_eq!(send(&st, mk_get()).await.0, StatusCode::OK, "still present");
    // Current ETag → 204.
    let (_, h, _) = send(&st, mk_get()).await;
    let etag = h.get(header::ETAG).unwrap().to_str().unwrap().to_string();
    let req = Request::builder()
        .method("DELETE")
        .uri("/v1/widget/1")
        .header(header::IF_MATCH, etag)
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&st, req).await.0, StatusCode::NO_CONTENT);
}

/// MOD-S1 — a function (GET) response is marked privately cacheable (`Cache-Control:
/// private` + `Vary: Authorization`), so a SHARED cache can't replay one caller's
/// (possibly identity-/ACL-dependent) representation to another.
#[tokio::test]
async fn function_response_is_privately_cacheable() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=cnt:wc&kind=function", &demo).await;
    let req = Request::builder()
        .method("GET")
        .uri("/v1/cnt:wc")
        .body(Body::from(&b"count a b c"[..]))
        .unwrap();
    let (s, h, _) = send(&st, req).await;
    assert_eq!(s, StatusCode::OK);
    let cc = h
        .get(header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(cc.contains("private"), "function response is private: {cc}");
    assert!(
        h.get(header::VARY).is_some(),
        "function response varies on Authorization"
    );
}

/// MIN-8 — a `201` deploy carries `Location` for the created verb, and a budget
/// rejection (`429`) carries an advisory `Retry-After`.
#[tokio::test]
async fn deploy_location_and_budget_retry_after_headers() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state();
    let req = Request::builder()
        .method("POST")
        .uri("/v1/modules?verb=loc:run&wall_ms=30000")
        .header(header::CONTENT_TYPE, "application/wasm")
        .body(Body::from(demo.clone()))
        .unwrap();
    let (s, h, _) = send(&st, req).await;
    assert_eq!(s, StatusCode::CREATED);
    assert_eq!(
        h.get(header::LOCATION).and_then(|v| v.to_str().ok()),
        Some("/v1/loc:run")
    );

    // An infinite loop trips the compute budget → 429 with Retry-After.
    let req = Request::builder()
        .method("POST")
        .uri("/v1/loc:run")
        .body(Body::from(&b"loop"[..]))
        .unwrap();
    let (s, h, _) = send(&st, req).await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
    assert!(
        h.get(header::RETRY_AFTER).is_some(),
        "429 carries Retry-After"
    );
}

/// M17 — a verb name is validated against the §Addressing grammar at deploy, so an
/// out-of-grammar name can never reach (and invalidate) the discovery document.
#[tokio::test]
async fn deploy_rejects_invalid_verb_name() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state();
    for bad in ["Run", "my-verb", "1st", "a_b"] {
        let (s, b) = upload(
            &st,
            &format!("verb=obj:{bad}"),
            Some("application/wasm"),
            &demo,
        )
        .await;
        assert_eq!(
            s,
            StatusCode::BAD_REQUEST,
            "name '{bad}' must be rejected: {b}"
        );
    }
    // A valid camelCase application name still deploys, and so do the reserved
    // accessor/hook names (with the kind their role requires).
    deploy_demo(&st, "verb=obj:doThing&kind=action", &demo).await;
    deploy_demo(
        &st,
        "verb=obj/{id}:onCreate&kind=action&object=allow",
        &demo,
    )
    .await;
}

/// C2 — function purity. A `function` (GET) verb must not mutate observable state
/// and must not invoke an action. Object writes are refused at runtime with
/// `403 forbidden-side-effect`; declaring a call to a deployed action is refused at
/// deploy with `400 invalid-call-graph` (so a function's advertised call graph
/// stays function-only); and a callee redeployed as an action later is caught at
/// runtime. Reads and function→function composition still work, keeping `GET`
/// safe/cacheable.
#[tokio::test]
async fn function_purity_blocks_writes_and_action_composition() {
    let obj = require!(read_artifact(OBJ), "obj_probe.wasm");
    let st = fresh_state();

    // --- MUST #1: a function may not mutate observable state ---
    deploy_demo(&st, "verb=fp/{id}:probe&kind=function", &obj).await;
    // get (read) — allowed; absent property → <none>, 200.
    let (s, b) = get(&st, "/v1/fp/1:probe?input=get%20greeting").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b.contains("<none>"), "{b}");
    // set (write) — refused: a GET MUST NOT mutate observable state.
    let (s, b) = get(&st, "/v1/fp/1:probe?input=set%20greeting%20hello").await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
    assert!(b.contains("forbidden-side-effect"), "{b}");
    // The write never landed — an action probe reads it back as absent.
    deploy_demo(&st, "verb=fp/{id}:act&kind=action", &obj).await;
    let (_, b) = post(&st, "/v1/fp/1:act", b"get greeting").await;
    assert!(
        b.contains("<none>"),
        "the denied write must not have persisted: {b}"
    );

    // --- MUST #2 at deploy: a function may not declare a call to an action ---
    deploy_demo(&st, "verb=fa:callee&kind=action", &obj).await;
    let (s, b) = upload(
        &st,
        "verb=fa:caller&kind=function&calls=fa:callee",
        Some("application/wasm"),
        &obj,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    assert!(b.contains("invalid-call-graph"), "{b}");

    // --- MUST #2: a function MAY compose another function ---
    deploy_demo(&st, "verb=ff:callee&kind=function", &obj).await;
    deploy_demo(&st, "verb=ff:caller&kind=function&calls=ff:callee", &obj).await;
    let (s, b) = get(&st, "/v1/ff:caller?input=call%20ff:callee%20get%20x").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(
        b.contains("<none>"),
        "function→function compose returns the callee's read: {b}"
    );

    // --- MUST #2 at runtime (defense): a callee redeployed as an action after the
    // edge was declared is still refused when the function tries to compose it. ---
    deploy_demo(&st, "verb=rc:callee&kind=function", &obj).await;
    deploy_demo(&st, "verb=rc:caller&kind=function&calls=rc:callee", &obj).await;
    deploy_demo(&st, "verb=rc:callee&kind=action", &obj).await; // now the edge is function→action
    let (s, b) = get(&st, "/v1/rc:caller?input=call%20rc:callee%20get%20x").await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
    assert!(b.contains("forbidden-side-effect"), "{b}");
}

/// M1 — an uploader cannot self-grant unbounded per-verb limits. Absurd
/// `fuel`/`mem_mb`/`wall_ms` are clamped to the server ceiling, and a `mem_mb` that
/// overflows the byte count is rejected (`400`) rather than wrapping.
#[tokio::test]
async fn upload_limits_are_clamped_to_ceiling() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state();
    let (s, b) = upload(
        &st,
        "verb=greedy:run&fuel=999999999999999&mem_mb=999999&wall_ms=999999999",
        Some("application/wasm"),
        &demo,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (_, disc) = get(&st, "/.well-known/restact").await;
    // The descriptor reports the clamped ceilings, not the requested values.
    assert!(
        disc.contains("\"maxComputeUnits\":100000000000"),
        "fuel not clamped: {disc}"
    );
    assert!(
        disc.contains("\"maxMemoryBytes\":536870912"),
        "memory not clamped: {disc}"
    ); // 512 MiB
    assert!(
        disc.contains("\"maxDurationSeconds\":30.0"),
        "wall not clamped: {disc}"
    ); // 30000 ms

    // A `mem_mb` that overflows usize × 1 MiB is rejected, not wrapped (M1.2).
    let overflow = 20_000_000_000_000_000u64; // ×1 MiB overflows usize on 64-bit
    let (s, b) = upload(
        &st,
        &format!("verb=ovf:run&mem_mb={overflow}"),
        Some("application/wasm"),
        &demo,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    assert!(b.contains("overflow"), "{b}");
}

/// C3 — the shared composition fuel budget is reserved at the compose boundary, so
/// a call tree cannot overspend it ~depth×. We measure one frame's cost K for a
/// bounded `burn`, then set the root's budget to ~1.5K: a parent that burns K and
/// then composes a child wanting another K must fail, because the child is fueled
/// from the REDUCED remaining (~0.5K). Before the fix, the child saw the full,
/// not-yet-reconciled budget and both frames ran (~2K total).
#[tokio::test]
async fn composition_shares_one_fuel_budget_across_frames() {
    use crate::wasm_exec::{DeployOptions, Limits, VerbKind};
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let store = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("exec");
    let anon = crate::auth::Principal::anonymous();
    let burn_opts = |fuel: u64, calls: &[&str]| DeployOptions {
        kind: VerbKind::Action,
        limits: Limits {
            fuel,
            ..Limits::default()
        },
        allowed_calls: calls.iter().map(|s| s.to_string()).collect(),
        source_media_type: "application/wasm".into(),
        policy: crate::policy::Policy::default_for("anonymous"),
        grant_compose: true,
        grant_data: false,
        grant_event: false,
        grant_llm: false,
        produces: None,
        description: None,
        runs_as_owner: false,
        invoker_grant: false,
        paused: false,
        deployed_by: None,
        stamp: Default::default(),
    };
    let n = 10_000_000u64;

    // Measure one frame's cost K for `burn N` under a generous (default) budget.
    exec.deploy("burn:solo", &demo, burn_opts(Limits::default().fuel, &[]))
        .expect("deploy solo");
    let (r, k) = exec.invoke_metered(
        "burn:solo",
        Some(VerbKind::Action),
        &anon,
        format!("burn {n}").into_bytes(),
    );
    // An older demo build predates the `burn`/`burncall` commands (the artifact is a
    // gitignored build product): skip, or panic under RESTACT_REQUIRE_DEMO=1 (restact#366).
    if matches!(&r, Err(crate::wasm_exec::InvokeError::Guest { code, .. }) if code == "unknown-command")
    {
        crate::require_artifact::missing(
            crate::require_artifact::Artifact::Demo,
            "demo.wasm with the `burn` command",
        );
        return;
    }
    assert!(r.is_ok(), "solo burn should fit a generous budget: {r:?}");
    assert!(k > 10_000, "burn should consume measurable fuel; got {k}");

    // Budget = ~1.5K: one such frame fits, two cannot.
    let budget = k + k / 2;
    exec.deploy("burn:b", &demo, burn_opts(Limits::default().fuel, &[]))
        .expect("deploy b");
    exec.deploy("burn:a", &demo, burn_opts(budget, &["burn:b"]))
        .expect("deploy a");

    // Ordering 1 — burn THEN compose: `a` burns K, then composes `b` which can't get
    // its K from the ~0.5K remaining, so the tree fails rather than overspending.
    let input = format!("burncall {n} burn:b burn {n}").into_bytes();
    let (r, consumed) = exec.invoke_metered("burn:a", Some(VerbKind::Action), &anon, input);
    assert!(
        r.is_err(),
        "two K-sized frames must not both run under a ~1.5K budget: {r:?}"
    );
    assert!(
        consumed <= budget,
        "tree consumed {consumed} > budget {budget} (overspend)"
    );

    // Ordering 2 — compose THEN burn (the adversarial case the boundary-debit missed,
    // C3): `a` composes `b` (which burns K) BEFORE `a` burns its own K. With a pure
    // boundary debit, `a` debited ~0 at the compose call, so `b` saw the full budget
    // and BOTH frames ran — a ~2× overspend reported as a saturated `budget`. With
    // reserve/lend/reclaim, `a` reclaims only ~0.5K after `b` returns, so its own
    // K-sized burn traps and the tree is bounded.
    let input = format!("callburn {n} burn:b burn {n}").into_bytes();
    let (r2, consumed2) = exec.invoke_metered("burn:a", Some(VerbKind::Action), &anon, input);
    assert!(
        r2.is_err(),
        "compose-before-burn must not let both frames run: {r2:?}"
    );
    assert!(
        consumed2 <= budget,
        "compose-first tree consumed {consumed2} > budget {budget}"
    );
}

#[tokio::test]
async fn object_property_acl_and_final() {
    let obj = require!(read_artifact(OBJ), "obj_probe.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=acl/{id}:probe&kind=action", &obj).await;
    // Declare write-denied, read-denied, and write-once properties.
    let (s, _, _) = send(
        &st,
        put_json(
            "/v1/acl/{id}:probe/props",
            br#"[{"name":"locked","acl":{"read":["public"],"write":["sub:nobody"]}},{"name":"secret","acl":{"read":["sub:nobody"],"write":["public"]}},{"name":"once","final":true}]"#,
        ),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);

    // Write-ACL denies anonymous → 403 forbidden.
    let (s, b) = post(&st, "/v1/acl/1:probe", b"set locked x").await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert!(b.contains("forbidden"), "{b}");
    // secret is publicly writable but not readable → reads back <none>.
    let (_, b) = post(&st, "/v1/acl/1:probe", b"set secret hush").await;
    assert!(b.contains("ok"), "{b}");
    let (_, b) = post(&st, "/v1/acl/1:probe", b"get secret").await;
    assert!(b.contains("<none>"), "{b}");
    // final: a second write → 409 property-final.
    let (_, b) = post(&st, "/v1/acl/1:probe", b"set once a").await;
    assert!(b.contains("ok"), "{b}");
    let (s, _) = post(&st, "/v1/acl/1:probe", b"set once b").await;
    assert_eq!(s, StatusCode::CONFLICT);
}

#[tokio::test]
async fn property_conflict_across_verbs_is_409() {
    let obj = require!(read_artifact(OBJ), "obj_probe.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=cfl:a&kind=action", &obj).await;
    deploy_demo(&st, "verb=cfl:b&kind=action", &obj).await;
    let (s, _, _) = send(&st, put_json("/v1/cfl:a/props", br#"[{"name":"tag"}]"#)).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    // A different verb on the same object cannot re-declare the same property.
    let (s, _, _) = send(&st, put_json("/v1/cfl:b/props", br#"[{"name":"tag"}]"#)).await;
    assert_eq!(s, StatusCode::CONFLICT);
}

#[tokio::test]
async fn object_capability_shape_lists_properties_children_and_verbs() {
    // ADR-0033: object::shape()/shape-at return an object's readable property
    // names + readable direct children + invokable verb names.
    let obj = require!(read_artifact(OBJ), "obj_probe.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=lib:probe&kind=action", &obj).await;
    // Seed the bound object and two direct children via the data plane.
    assert_eq!(
        send(&st, put_json("/v1/lib", br#"{"title":"root"}"#))
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        send(&st, put_json("/v1/lib/a", br#"{"x":"1"}"#)).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        send(&st, put_json("/v1/lib/b", br#"{"y":"2"}"#)).await.0,
        StatusCode::NO_CONTENT
    );

    // shape of `this` (lib): properties {title}, children {lib/a,lib/b}, verbs {probe}.
    let (s, body) = post(&st, "/v1/lib:probe", b"shape").await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert!(body.contains("props=[title]"), "props: {body}");
    assert!(
        body.contains("lib/a") && body.contains("lib/b"),
        "children: {body}"
    );
    assert!(body.contains("verbs=[probe]"), "verbs: {body}");

    // shape-at another object by path.
    let (_, body) = post(&st, "/v1/lib:probe", b"shapeat lib/a").await;
    assert!(body.contains("props=[x]"), "shape-at: {body}");
}

#[tokio::test]
async fn object_capability_set_at_intersects_caller_authority() {
    // ADR-0033: object::set-at writes a property on ANOTHER object, gated exactly
    // as a data-plane PUT by the runs-as-caller — the cross-object write-policy
    // intersection (confused-deputy mitigation). A verb can't write what its
    // caller couldn't.
    let obj = require!(read_artifact(OBJ), "obj_probe.wasm");
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);

    // A public-execute probe bound to object "tool".
    let req = Request::builder()
        .method("POST")
        .uri("/v1/modules?verb=tool:probe&kind=action")
        .header(header::AUTHORIZATION, format!("Bearer {alice}"))
        .header(header::CONTENT_TYPE, "application/wasm")
        .body(Body::from(obj.clone()))
        .unwrap();
    assert_eq!(send(&st, req).await.0, StatusCode::CREATED);

    // alice creates target object "data" (first-writer-owns → alice; default
    // object $policy.write = owner-only).
    assert_eq!(
        put_json_as(&st, "/v1/data", &alice, br#"{"seed":"0"}"#).await,
        StatusCode::NO_CONTENT
    );

    // bob invokes the probe (running as bob) and tries to write data.field →
    // forbidden (bob couldn't write alice's owner-only object via the data plane).
    let (_, body) = post_as(&st, "/v1/tool:probe", &bob, b"setat data field B").await;
    assert!(
        body.contains("forbidden"),
        "bob's set-at must be forbidden: {body}"
    );
    let (_, d) = get_as(&st, "/v1/data", &alice).await;
    assert!(
        !d.contains("field"),
        "bob's denied set-at must not persist: {d}"
    );

    // alice invokes the probe (running as alice) and writes data.field → ok,
    // commits synchronously, visible via the data plane.
    let (s, body) = post_as(&st, "/v1/tool:probe", &alice, b"setat data field A").await;
    assert_eq!(s, StatusCode::OK, "alice's set-at: {body}");
    let (_, d) = get_as(&st, "/v1/data", &alice).await;
    assert!(
        d.contains("field") && d.contains('A'),
        "alice's set-at must persist: {d}"
    );

    // set-at targeting the verb's OWN bound object ("tool") routes to the buffered
    // `set` (ADR-0033) and still persists on success — verify it lands.
    let (s, _) = post_as(&st, "/v1/tool:probe", &alice, b"setat tool selfkey S").await;
    assert_eq!(s, StatusCode::OK);
    let (_, t) = get_as(&st, "/v1/tool", &alice).await;
    assert!(
        t.contains("selfkey") && t.contains('S'),
        "self set-at must persist: {t}"
    );
}

#[tokio::test]
async fn object_capability_shape_read_filters_properties_and_children() {
    // ADR-0033 security: shape/shape-at apply the SAME read gate as GET /v1 — a
    // caller who can't read a property does NOT see its name, and a child object
    // with no caller-readable property is OMITTED (no existence oracle).
    let obj = require!(read_artifact(OBJ), "obj_probe.wasm");
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);

    // A probe on vault + vault/{id} declaring a public-read prop and an alice-only
    // prop (both publicly writable so alice can seed). Deployed + property-declared
    // by alice — with auth on, anonymous may not manage verbs (M3); execute stays
    // public so bob can still invoke, and the property ACLs use explicit matchers.
    deploy_demo_as(&st, "verb=vault:probe&kind=action&exec=public", &alice, &obj).await;
    deploy_demo_as(&st, "verb=vault/{id}:probe&kind=action&exec=public", &alice, &obj).await;
    let acl = br#"[{"name":"pub","acl":{"read":["public"],"write":["public"]}},{"name":"sec","acl":{"read":["sub:alice"],"write":["public"]}}]"#;
    assert_eq!(
        put_json_as(&st, "/v1/vault:probe/props", &alice, acl).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        put_json_as(&st, "/v1/vault/{id}:probe/props", &alice, acl).await,
        StatusCode::NO_CONTENT
    );

    // Parent vault has both props; child vault/1 holds ONLY the alice-only prop.
    assert_eq!(
        put_json_as(&st, "/v1/vault", &alice, br#"{"pub":"p","sec":"s"}"#).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        put_json_as(&st, "/v1/vault/1", &alice, br#"{"sec":"s"}"#).await,
        StatusCode::NO_CONTENT
    );

    // PROPERTY filter: bob's shape(vault) shows `pub`, never `sec`; alice sees both.
    let (_, b) = post_as(&st, "/v1/vault:probe", &bob, b"shape").await;
    assert!(b.contains("pub"), "bob must see the public prop: {b}");
    assert!(
        !b.contains("sec"),
        "bob must NOT see the alice-only prop in shape: {b}"
    );
    let (_, a) = post_as(&st, "/v1/vault:probe", &alice, b"shape").await;
    assert!(
        a.contains("pub") && a.contains("sec"),
        "alice sees both props: {a}"
    );

    // CHILD filter: vault/1's only prop is alice-only, so bob (non-owner, no
    // readable property there) must NOT see it as a child; alice does.
    assert!(
        a.contains("vault/1"),
        "alice's shape lists the readable child: {a}"
    );
    assert!(
        !b.contains("vault/1"),
        "bob must NOT see the unreadable child: {b}"
    );

    // shape-at applies the same property filter on a foreign path.
    let (_, bsa) = post_as(&st, "/v1/vault:probe", &bob, b"shapeat vault").await;
    assert!(
        bsa.contains("pub") && !bsa.contains("sec"),
        "shape-at filters props: {bsa}"
    );
}

#[tokio::test]
async fn object_capability_set_at_rejects_reserved_and_shared_namespaces() {
    // ADR-0033 confinement: set-at may not forge another object's $policy/$owner
    // nor name an internal @shared/<def> key (would bypass a property ACL).
    let obj = require!(read_artifact(OBJ), "obj_probe.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=tool:probe&kind=action", &obj).await;
    assert_eq!(
        send(&st, put_json("/v1/data", br#"{"k":"v"}"#)).await.0,
        StatusCode::NO_CONTENT
    );

    // Reserved property names ($owner / $policy) → rejected, no persistence.
    let (_, b1) = post(&st, "/v1/tool:probe", b"setat data $owner mallory").await;
    assert!(
        b1.contains("forbidden") || b1.contains("reserved"),
        "$owner set-at must be rejected: {b1}"
    );
    let (_, b2) = post(&st, "/v1/tool:probe", b"setat data $policy x").await;
    assert!(
        b2.contains("forbidden") || b2.contains("reserved"),
        "$policy set-at must be rejected: {b2}"
    );
    // The internal @shared/<def> namespace is unaddressable → rejected.
    let (_, b3) = post(&st, "/v1/tool:probe", b"setat @shared/tool:probe note x").await;
    assert!(
        b3.contains("forbidden"),
        "@shared path set-at must be rejected: {b3}"
    );
    // None of the above wrote anything to `data`.
    let (_, d) = get(&st, "/v1/data").await;
    assert!(
        !d.contains("mallory") && !d.contains("$owner") && !d.contains("$policy"),
        "no forge: {d}"
    );
}

// =========================================================================
// restact-sdk authored verbs (ADR-0036)
// =========================================================================

#[tokio::test]
async fn restact_sdk_function_deploys_and_invokes() {
    // ADR-0036: a verb authored with `restact-sdk` (a `Verb` impl + `export_verb!`,
    // built with plain `cargo build --target wasm32-wasip2`) is an ordinary
    // `plugin`-world component — it deploys + invokes exactly like a hand-written
    // one. Verifies the SDK's pub_export_macro wiring produces a valid `invoke`.
    let wc = require!(read_artifact(SDK_WC), "word_count_sdk.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=wcsdk:count&kind=function", &wc).await;
    let (s, body) = get(&st, "/v1/wcsdk:count?input=alpha%20beta%20gamma%20delta").await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(
        body.trim(),
        "4",
        "word-count-sdk should count 4 words: {body}"
    );
    // The SDK's default (no-feature) build targets the minimal `plugin` world.
    let (_, meta) = get(&st, "/v1/wcsdk:count/meta").await;
    let v: serde_json::Value = serde_json::from_str(&meta).unwrap();
    assert_eq!(v["verb"]["capabilities"]["world"], "plugin");

    // Error path: the SDK verb returns `Error::invalid_input` on non-UTF-8 input
    // (exercises `ErrorExt` + the host's guest-code→status mapping → 422).
    let req = Request::builder()
        .method("GET")
        .uri("/v1/wcsdk:count")
        .body(Body::from(vec![0xff, 0xfe]))
        .unwrap();
    let (s, _, body) = send(&st, req).await;
    assert_eq!(
        s,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        String::from_utf8_lossy(&body)
    );
    assert!(
        String::from_utf8_lossy(&body).contains("invalid-input"),
        "problem+json carries the code: {}",
        String::from_utf8_lossy(&body)
    );
}

// restact#306: a verb must only see COARSE wall and monotonic clocks (1 ms, no
// jitter), so a nanosecond monotonic read cannot serve as a Spectre-style timer
// against co-resident tenants. `examples/clock-probe-sdk` spins on `Instant::now()`
// / `SystemTime::now()` and reports every distinct reading in nanoseconds.
#[tokio::test]
async fn verb_clocks_are_coarse_one_millisecond() {
    // Skips when the fixture is unbuilt, unless RESTACT_REQUIRE_SDK=1 (CI's host-tests, which
    // builds it) where a missing artifact is a failure.
    let wasm = match read_artifact(SDK_CLOCK) {
        Some(v) => v,
        None if std::env::var("RESTACT_REQUIRE_SDK").as_deref() == Ok("1") => panic!(
            "RESTACT_REQUIRE_SDK=1 but clock_probe_sdk.wasm is not built (cd examples/clock-probe-sdk && cargo build --release --target wasm32-wasip2)"
        ),
        None => {
            crate::require_artifact::missing(crate::require_artifact::Artifact::Demo, "clock_probe_sdk.wasm");
            return;
        }
    };
    let st = fresh_state();
    deploy_demo(&st, "verb=clk:probe&kind=function", &wasm).await;
    let (s, body) = get(&st, "/v1/clk:probe").await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let list = |tag: &str| -> Vec<u128> {
        body.lines()
            .find_map(|l| l.strip_prefix(tag))
            .unwrap_or_else(|| panic!("no {tag} line in {body:?}"))
            .split(',')
            .map(|n| n.parse().unwrap())
            .collect()
    };
    let mono = list("mono:");
    let wall = list("wall:");
    // Positive control: the clock DID advance (a frozen clock would make the
    // multiple-of-1ms assertion vacuous).
    assert!(mono.len() >= 2, "monotonic clock never advanced: {mono:?}");
    assert!(wall.len() >= 2, "wall clock never advanced: {wall:?}");
    for n in &mono {
        assert_eq!(n % 1_000_000, 0, "monotonic reading {n} ns is finer than 1 ms: {mono:?}");
    }
    for n in &wall {
        assert_eq!(n % 1_000_000, 0, "wall reading {n} ns is finer than 1 ms: {wall:?}");
    }
}

// restact#198: the AUTHORITATIVE pin of what an untrusted JS verb can see, through the REAL
// wasm32-wasip2 js-runner (the runner crate's native test is a superset: the native QuickJS
// build also has `Atomics`, which `CONFIG_ATOMICS` compiles out under `__wasi__`). Fails on any
// addition or removal, so an rquickjs bump that widens the globals is reviewed.
#[tokio::test]
async fn js_runner_verb_globals_are_exactly_the_pinned_allowlist() {
    let st = match js_auth_state() {
        Some(s) => s,
        None => {
            require_js_or_skip("js-runner unavailable (restact#198 globals pin)");
            return;
        }
    };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let src = "function invoke(i){ return JSON.stringify(Object.getOwnPropertyNames(globalThis).sort()); }";
    let (s, b) = upload_src_as(&st, "verb=glob:probe&kind=action&lang=text/javascript", &alice, "text/javascript", src).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = post_as(&st, "/v1/glob:probe", &alice, b"x").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let mut got: Vec<String> = serde_json::from_str(&b).unwrap();
    got.sort();
    let mut want: Vec<String> = [
        "AggregateError",
        "Array",
        "ArrayBuffer",
        "AsyncDisposableStack",
        "atob",
        "BigInt",
        "BigInt64Array",
        "BigUint64Array",
        "Boolean",
        "btoa",
        "caller",
        "compose",
        "console",
        "DataView",
        "Date",
        "decodeURI",
        "decodeURIComponent",
        "DisposableStack",
        "DOMException",
        "encodeURI",
        "encodeURIComponent",
        "Error",
        "escape",
        "eval",
        "EvalError",
        "FinalizationRegistry",
        "Float16Array",
        "Float32Array",
        "Float64Array",
        "Function",
        "globalThis",
        "Infinity",
        "Int16Array",
        "Int32Array",
        "Int8Array",
        "InternalError",
        "invoke",
        "isFinite",
        "isNaN",
        "Iterator",
        "JSON",
        "llm",
        "log",
        "Map",
        "Math",
        "NaN",
        "Number",
        "obj",
        "Object",
        "parseFloat",
        "parseInt",
        "performance",
        "Promise",
        "Proxy",
        "publish",
        "queueMicrotask",
        "RangeError",
        "ReferenceError",
        "Reflect",
        "RegExp",
        "Set",
        "SharedArrayBuffer",
        "String",
        "SuppressedError",
        "Symbol",
        "SyntaxError",
        "TypeError",
        "Uint16Array",
        "Uint32Array",
        "Uint8Array",
        "Uint8ClampedArray",
        "undefined",
        "unescape",
        "URIError",
        "WeakMap",
        "WeakRef",
        "WeakSet",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    want.sort();
    let extra: Vec<&String> = got.iter().filter(|g| !want.contains(g)).collect();
    let missing: Vec<&String> = want.iter().filter(|w| !got.contains(w)).collect();
    assert!(extra.is_empty() && missing.is_empty(), "verb-visible globals drifted. unexpected: {extra:?}; missing: {missing:?}");
}

#[tokio::test]
async fn restact_sdk_compose_action_composes_callee() {
    // ADR-0036: the `compose` feature selects the `plugin-compose` world and
    // exposes `restact_sdk::compose`. A composing SDK action invokes a declared
    // callee under the shared budget, exactly like the hand-written `summarize`.
    let wc = require!(read_artifact(SDK_WC), "word_count_sdk.wasm");
    let sum = require!(read_artifact(SDK_SUM), "summarize_sdk.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=wcsdk:count&kind=function", &wc).await;
    deploy_demo(&st, "verb=ssdk:run&kind=action&calls=wcsdk:count", &sum).await;
    let (s, body) = post(&st, "/v1/ssdk:run", b"alpha beta gamma").await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(
        body.trim(),
        "words=3",
        "summarize-sdk should compose the count: {body}"
    );
    // The compose-feature build targets plugin-compose (advertises the compose cap).
    let (_, meta) = get(&st, "/v1/ssdk:run/meta").await;
    let v: serde_json::Value = serde_json::from_str(&meta).unwrap();
    assert_eq!(v["verb"]["capabilities"]["world"], "plugin-compose");
}

// =========================================================================
// Accessor dispatch: :set + :list (ADR-0037)
// =========================================================================

#[tokio::test]
async fn accessor_list_dispatches_on_get_when_no_get() {
    // ADR-0037: GET prefers :get (own representation) then :list (collection
    // enumeration). With only :list deployed, GET dispatches to it.
    let wc = require!(read_artifact(WC), "word_count.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=things:list&kind=function", &wc).await;
    let (s, body) = get(&st, "/v1/things?input=a%20b%20c").await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(
        body.trim(),
        "3",
        ":list (word-count over 'a b c') dispatched: {body}"
    );
}

#[tokio::test]
async fn accessor_get_precedes_list() {
    // ADR-0037: when BOTH :get and :list resolve, :get (own representation) wins.
    let wc = require!(read_artifact(WC), "word_count.wasm");
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state();
    // Deploy :list FIRST so the assertion proves preference is name-driven, not
    // deploy-order-driven.
    deploy_demo(&st, "verb=dual:list&kind=function", &wc).await;
    deploy_demo(&st, "verb=dual:get&kind=function", &demo).await;
    // :get = demo echo → returns the marker; :list = word-count → would return "2".
    let (s, body) = get(&st, "/v1/dual?input=echo%20getwins").await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert!(body.contains("getwins"), ":get must win over :list: {body}");
}

#[tokio::test]
async fn accessor_name_preference_beats_ancestry_specificity() {
    // ADR-0037: within a method, candidate-NAME preference is applied before
    // ancestry specificity — each candidate resolves through the full ancestry walk,
    // and the first candidate that resolves ANYWHERE wins. So a less-specific `:set`
    // on the parent preempts a more-specific `:update` on the `{id}` for a PATCH.
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let wc = require!(read_artifact(WC), "word_count.wasm");
    let st = fresh_state();
    // Distinguishable handlers: parent `:set` = word-count (returns the word COUNT);
    // more-specific `{id}:update` = demo echo (returns the input verbatim). Both are
    // actions (the kind `:set`/`:update` require).
    deploy_demo(&st, "verb=cfg:set&kind=action", &wc).await; // parent (wildcard ancestor)
    deploy_demo(&st, "verb=cfg/{id}:update&kind=action", &demo).await; // more specific
                                                                       // PATCH /v1/cfg/1 "echo HIT": candidates [set, update]; `cfg:set` resolves first
                                                                       // and wins despite being less specific → word-count returns "2" (not demo's "HIT").
    let req = Request::builder()
        .method("PATCH")
        .uri("/v1/cfg/1")
        .body(Body::from(&b"echo HIT"[..]))
        .unwrap();
    let (s, _, body) = send(&st, req).await;
    let out = String::from_utf8_lossy(&body);
    assert_eq!(s, StatusCode::OK, "{out}");
    assert_eq!(
        out.trim(),
        "2",
        "parent :set (word-count) preempted the more-specific :update (demo echo): {out}"
    );
}

#[tokio::test]
async fn accessor_set_dispatches_on_patch() {
    // ADR-0037: PATCH prefers :set (partial/property write) then :update.
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=widget:set&kind=action", &demo).await;
    let req = Request::builder()
        .method("PATCH")
        .uri("/v1/widget")
        .body(Body::from(&b"echo SETHIT"[..]))
        .unwrap();
    let (s, _, body) = send(&st, req).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert!(
        String::from_utf8_lossy(&body).contains("SETHIT"),
        ":set dispatched on PATCH"
    );
}

#[tokio::test]
async fn accessor_patch_falls_back_to_update_when_no_set() {
    // ADR-0037 back-compat: a PATCH still reaches a `:update`-only object.
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=widget:update&kind=action", &demo).await;
    let req = Request::builder()
        .method("PATCH")
        .uri("/v1/widget")
        .body(Body::from(&b"echo UPDHIT"[..]))
        .unwrap();
    let (s, _, body) = send(&st, req).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert!(
        String::from_utf8_lossy(&body).contains("UPDHIT"),
        "PATCH fell back to :update"
    );
}

#[tokio::test]
async fn accessor_put_does_not_dispatch_to_set() {
    // ADR-0037: PUT → :update only, never :set. With only :set deployed, PUT bypasses
    // it and serves the data plane (stored write) — :set is PATCH-only.
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=gadget:set&kind=action", &demo).await;
    assert_eq!(
        send(&st, put_json("/v1/gadget", br#"{"k":"v"}"#)).await.0,
        StatusCode::NO_CONTENT
    );
    // The stored data is what a PUT wrote — not demo's echo output.
    let (s, body) = get(&st, "/v1/gadget").await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        body.contains("\"k\":\"v\""),
        "PUT stored data, did not invoke :set: {body}"
    );
}

#[tokio::test]
async fn discovery_advertises_set_list_accessor_feature() {
    // ADR-0037: the set-list-accessors feature is advertised when dispatch is on.
    let st = fresh_state();
    let (_, body) = get(&st, "/.well-known/restact").await;
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    let feats = v["service"]["features"].as_array().unwrap();
    assert!(
        feats.iter().any(|f| f == "set-list-accessors"),
        "feature advertised"
    );
    // OPTIONS advertises PATCH once a :set resolves.
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    deploy_demo(&st, "verb=gizmo:set&kind=action", &demo).await;
    let req = Request::builder()
        .method("OPTIONS")
        .uri("/v1/gizmo")
        .body(Body::empty())
        .unwrap();
    let (s, headers, _) = send(&st, req).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let allow = headers
        .get(axum::http::header::ALLOW)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        allow.contains("PATCH"),
        "OPTIONS advertises PATCH for :set: {allow}"
    );
}

#[tokio::test]
async fn accessor_mediated_write_does_not_fire_lifecycle_hook() {
    // ADR-0037 × ADR-0035/0039: lifecycle hooks fire on the underlying OBJECT WRITE,
    // not on the HTTP verb. A PATCH served by a `:update` accessor returns before the
    // data plane; the accessor verb here (the `demo` echo, NOT granted `object`)
    // performs no object-data write, so no `onChange` fires. (An accessor that DID
    // write via `object.set` would fire `onChange` — the hook reacts to the write.)
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let hook = require!(read_artifact(LIFECYCLE), "lifecycle_hook.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=acct/{id}:update&kind=action", &demo).await;
    deploy_demo(
        &st,
        "verb=acct/{id}:onChange&kind=action&object=allow",
        &hook,
    )
    .await;
    let req = Request::builder()
        .method("PATCH")
        .uri("/v1/acct/1")
        .body(Body::from(&b"echo X"[..]))
        .unwrap();
    let (s, _, body) = send(&st, req).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    // The accessor wrote no object data → no onChange → no hooklog object.
    assert_eq!(
        get(&st, "/v1/hooklog").await.0,
        StatusCode::NOT_FOUND,
        "non-writing accessor fires no onChange"
    );
}

// =========================================================================
// Lifecycle hooks (ADR-0035)
// =========================================================================

#[tokio::test]
async fn lifecycle_hooks_fire_on_create_change_and_delete() {
    // ADR-0035/0039: a data-plane PUT/DELETE fires the bound object's
    // onCreate/onChange/onDelete hook verb (an action, run under registrant
    // authority — the hook verb's owner). The example hook records the event payload
    // on a SEPARATE `hooklog` object (via set-at), so the firing is observable
    // without writing back to the mutated object. (Here caller == registrant ==
    // anonymous, so the recorded subject is unchanged.)
    let hook = require!(read_artifact(LIFECYCLE), "lifecycle_hook.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=widget/{id}:onCreate&kind=action", &hook).await;
    deploy_demo(&st, "verb=widget/{id}:onChange&kind=action", &hook).await;
    deploy_demo(&st, "verb=widget/{id}:onDelete&kind=action", &hook).await;

    // First PUT creates widget/1 → onCreate fires.
    assert_eq!(
        send(&st, put_json("/v1/widget/1", br#"{"color":"red"}"#))
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    let (s, log) = get(&st, "/v1/hooklog").await;
    assert_eq!(s, StatusCode::OK, "hooklog after create: {log}");
    assert!(
        log.contains("onCreate") && log.contains("widget/1"),
        "onCreate fired for widget/1: {log}"
    );

    // Second PUT mutates the existing object → onChange fires (it has a stored
    // `$owner` now, so `existed` is true).
    assert_eq!(
        send(&st, put_json("/v1/widget/1", br#"{"color":"blue"}"#))
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    let (_, log) = get(&st, "/v1/hooklog").await;
    assert!(log.contains("onChange"), "onChange fired on re-PUT: {log}");

    // DELETE → onDelete fires AFTER the delete (acts on `path`, not the gone data).
    assert_eq!(delete(&st, "/v1/widget/1").await, StatusCode::NO_CONTENT);
    let (_, log) = get(&st, "/v1/hooklog").await;
    assert!(log.contains("onDelete"), "onDelete fired on delete: {log}");
}

/// C4 — lifecycle hooks run under REGISTRANT authority (ADR-0039), the decisive
/// two-principal case the older anonymous tests can't distinguish. bob owns a
/// `hooklog` object that only bob may write, and deploys an `onCreate` hook (which
/// records the event on `hooklog` via `set-at`). When ALICE creates the bound
/// object, the hook fires and STILL writes bob's hooklog — proving it ran as bob,
/// not alice (under caller authority alice could not write bob's hooklog, so the
/// log would be absent). The triggering subject (alice) appears in the payload as
/// information only.
#[tokio::test]
async fn lifecycle_hook_runs_as_registrant_not_caller() {
    let hook = require!(read_artifact(LIFECYCLE), "lifecycle_hook.wasm");
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);

    // bob owns hooklog (default $policy.write = owner → only bob may write it).
    assert_eq!(
        put_json_as(&st, "/v1/hooklog", &bob, br#"{"seed":"x"}"#).await,
        StatusCode::NO_CONTENT
    );
    // Confirm the gate is real: alice cannot write bob's hooklog directly.
    assert_eq!(
        put_json_as(&st, "/v1/hooklog", &alice, br#"{"x":"y"}"#).await,
        StatusCode::FORBIDDEN,
        "alice must not be able to write bob's hooklog directly"
    );

    // bob registers the onCreate hook on widget/{id} (registrant = bob).
    let (s, b) = upload_as(
        &st,
        "verb=widget/{id}:onCreate&kind=action&object=allow",
        &bob,
        &hook,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");

    // alice creates widget/1 → onCreate fires. The hook records on bob's hooklog.
    assert_eq!(
        put_json_as(&st, "/v1/widget/1", &alice, br#"{"color":"red"}"#).await,
        StatusCode::NO_CONTENT
    );

    // The hook's write LANDED on bob's hooklog → it ran as bob (registrant). Under
    // caller authority it would have run as alice and been denied (no `last` key).
    let (s, log) = get_as(&st, "/v1/hooklog", &bob).await;
    assert_eq!(s, StatusCode::OK, "{log}");
    assert!(
        log.contains("last"),
        "registrant-authority hook wrote bob's hooklog: {log}"
    );
    assert!(log.contains("onCreate"), "the recorded event: {log}");
    // The triggering caller's subject rides in the payload as info only.
    assert!(
        log.contains("alice"),
        "the triggering subject is conveyed in the payload: {log}"
    );
}

#[tokio::test]
async fn lifecycle_hook_onchange_after_nonput_creation() {
    // ADR-0035/0039: `was_created` is "no stored data before THIS write", decided
    // under the object lock — independent of HOW the object first appeared. Hooks
    // fire on ANY object write (the data plane AND the `object` capability), so a
    // capability `set` that first materializes the object fires onCreate; a later
    // data-plane PUT to it fires onChange, never onCreate. Guards against a
    // regression that keyed create/change off "did this PUT body introduce $owner"
    // instead of the prior-existence check.
    let hook = require!(read_artifact(LIFECYCLE), "lifecycle_hook.wasm");
    let obj = require!(read_artifact(OBJ), "obj_probe.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=gizmo/{id}:probe&kind=action&object=allow", &obj).await;
    deploy_demo(&st, "verb=gizmo/{id}:onCreate&kind=action", &hook).await;
    deploy_demo(&st, "verb=gizmo/{id}:onChange&kind=action", &hook).await;

    // Create gizmo/1 via the object capability → its first write fires onCreate.
    let (_, b) = post(&st, "/v1/gizmo/1:probe", b"set k v").await;
    assert!(b.contains("ok"), "{b}");
    let (s, log) = get(&st, "/v1/hooklog").await;
    assert_eq!(
        s,
        StatusCode::OK,
        "capability creation fires onCreate: {log}"
    );
    assert!(
        log.contains("onCreate"),
        "capability creation fired onCreate: {log}"
    );

    // A data-plane PUT to the already-existing object → onChange, never onCreate.
    // The hook records only the LAST event, so onChange overwrites the onCreate.
    assert_eq!(
        send(&st, put_json("/v1/gizmo/1", br#"{"k2":"v2"}"#))
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    let (s, log) = get(&st, "/v1/hooklog").await;
    assert_eq!(s, StatusCode::OK, "{log}");
    assert!(
        log.contains("onChange"),
        "must be onChange after prior creation: {log}"
    );
    assert!(
        !log.contains("onCreate"),
        "the last event must be onChange, not onCreate: {log}"
    );
}

#[tokio::test]
async fn lifecycle_hook_must_be_an_action() {
    // ADR-0035: a reserved hook name (onCreate/onChange/onDelete) deployed as a
    // function is rejected at deploy — the host invokes it as the side-effecting
    // action it is. (Mirrors the accessor kind gate, ADR-0031.)
    let hook = require!(read_artifact(LIFECYCLE), "lifecycle_hook.wasm");
    let st = fresh_state();
    let (s, body) = upload(
        &st,
        "verb=widget:onChange&kind=function",
        Some("application/wasm"),
        &hook,
    )
    .await;
    assert_eq!(
        s,
        StatusCode::BAD_REQUEST,
        "function-kind hook must be rejected: {body}"
    );
    assert!(body.contains("must be an action"), "{body}");
}

#[tokio::test]
async fn lifecycle_hook_failure_keeps_the_mutation() {
    // ADR-0035: hooks are best-effort — a hook that errors/traps is logged and the
    // data-plane mutation is KEPT (a buggy hook can't brick writes). Deploy the
    // hook with `object=deny` so its set-at is forbidden and it returns an error.
    let hook = require!(read_artifact(LIFECYCLE), "lifecycle_hook.wasm");
    let st = fresh_state();
    deploy_demo(
        &st,
        "verb=flaky/{id}:onCreate&kind=action&object=deny",
        &hook,
    )
    .await;

    // PUT succeeds (204) even though the hook fails; the object is persisted.
    assert_eq!(
        send(&st, put_json("/v1/flaky/1", br#"{"k":"v"}"#)).await.0,
        StatusCode::NO_CONTENT
    );
    let (s, body) = get(&st, "/v1/flaky/1").await;
    assert_eq!(
        s,
        StatusCode::OK,
        "mutation kept despite failing hook: {body}"
    );
    assert!(body.contains("\"k\":\"v\""), "{body}");
    // The denied hook never wrote its log object.
    assert_eq!(get(&st, "/v1/hooklog").await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn lifecycle_hooks_disabled_does_not_fire_and_omits_feature() {
    // ADR-0035: with RESTACT_LIFECYCLE_HOOKS=off a deployed hook verb is inert and
    // discovery does not advertise the `lifecycle-hooks` feature.
    let hook = require!(read_artifact(LIFECYCLE), "lifecycle_hook.wasm");
    let st = fresh_state_no_hooks();
    deploy_demo(&st, "verb=widget/{id}:onCreate&kind=action", &hook).await;
    assert_eq!(
        send(&st, put_json("/v1/widget/1", br#"{"color":"red"}"#))
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    // The hook never AUTO-fired → no log object.
    assert_eq!(get(&st, "/v1/hooklog").await.0, StatusCode::NOT_FOUND);

    // ...but the flag disables only AUTO-firing: the hook is still an ordinary
    // action, directly invocable as a plain verb (ADR-0035). A regression that
    // unregistered hooks when off would fail here.
    let (s, _) = post(&st, "/v1/widget/1:onCreate", b"onCreate").await;
    assert_eq!(
        s,
        StatusCode::OK,
        "a disabled hook is still directly invocable"
    );
    let (s, log) = get(&st, "/v1/hooklog").await;
    assert_eq!(s, StatusCode::OK, "direct invocation wrote the log: {log}");
    assert!(log.contains("onCreate"), "{log}");

    let (_, body) = get(&st, "/.well-known/restact").await;
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["service"]["lifecycleHooks"], false);
    let feats = v["service"]["features"].as_array().unwrap();
    assert!(
        !feats.iter().any(|f| f == "lifecycle-hooks"),
        "feature must be omitted when off"
    );
}

#[tokio::test]
async fn discovery_advertises_lifecycle_hook_role_and_feature() {
    // ADR-0035: a deployed hook verb is tagged role="lifecycle-hook" in its
    // descriptor, and the feature + service flag are advertised when enabled.
    let hook = require!(read_artifact(LIFECYCLE), "lifecycle_hook.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=widget/{id}:onChange&kind=action", &hook).await;
    let (_, body) = get(&st, "/.well-known/restact").await;
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["service"]["lifecycleHooks"], true);
    let feats = v["service"]["features"].as_array().unwrap();
    assert!(
        feats.iter().any(|f| f == "lifecycle-hooks"),
        "feature advertised when on"
    );
    let verbs = v["verbs"].as_array().unwrap();
    let entry = verbs
        .iter()
        .find(|e| e["route"] == "widget/{id}:onChange")
        .expect("hook in discovery");
    assert_eq!(entry["verb"]["role"], "lifecycle-hook");
}

#[tokio::test]
async fn verb_descriptor_renders_world_produces_and_props() {
    let obj = require!(read_artifact(OBJ), "obj_probe.wasm");
    let wc = require!(read_artifact(WC), "word_count.wasm");
    let st = fresh_state();

    // obj-probe imports object + compose → world "plugin-object-compose"; deploy
    // it with a declared output media type, then declare a data property.
    deploy_demo(
        &st,
        "verb=desc/{id}:probe&kind=action&produces=text/html",
        &obj,
    )
    .await;
    let (s, _, _) = send(
        &st,
        put_json(
            "/v1/desc/{id}:probe/props",
            br#"[{"name":"tag","scope":"shared"}]"#,
        ),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);

    let (s, body) = get(&st, "/v1/desc/{id}:probe/meta").await;
    assert_eq!(s, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["verb"]["capabilities"]["world"], "plugin-object-compose");
    assert_eq!(v["verb"]["produces"], "text/html");
    let props = v["verb"]["dataProperties"]
        .as_array()
        .expect("dataProperties array");
    assert!(props.iter().any(|p| p["name"] == "tag"));

    // word-count imports neither object nor compose → world "plugin".
    deploy_demo(&st, "verb=wc:only&kind=function", &wc).await;
    let (_, body) = get(&st, "/v1/wc:only/meta").await;
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["verb"]["capabilities"]["world"], "plugin");
}

#[tokio::test]
async fn bare_verb_rejects_non_get_post_methods() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=br:run", &demo).await;
    // A bare verb path (no /property) supports GET (function) / POST (action);
    // PUT and DELETE on it → 405.
    let (s, body) = send_method(&st, "PUT", "/v1/br:run").await;
    assert_eq!(s, StatusCode::METHOD_NOT_ALLOWED);
    assert!(body.contains("method-not-allowed"), "{body}");
    let (s, _) = send_method(&st, "DELETE", "/v1/br:run").await;
    assert_eq!(s, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn data_plane_rejects_malformed_json_and_oversize_payload() {
    let st = fresh_state();
    // A body that is not even valid JSON → 400 (the parse-error branch).
    let (s, _, body) = send(&st, put_json("/v1/dj/1", b"this is not json")).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(
        String::from_utf8_lossy(&body).contains("body must be a JSON object"),
        "{}",
        String::from_utf8_lossy(&body)
    );

    // A single property value over the per-object byte cap → 413 object-too-large.
    let big = "x".repeat(1_100_000);
    let payload = serde_json::json!({ "big": big });
    let (s, _, body) = send(
        &st,
        put_json("/v1/dj/2", serde_json::to_vec(&payload).unwrap().as_slice()),
    )
    .await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(String::from_utf8_lossy(&body).contains("object-too-large"));
}

#[tokio::test]
async fn put_code_preconditions_and_validation() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=pcv:op&kind=function", &demo).await;

    let put_code = |ct: &'static str, im: Option<&'static str>, body: Vec<u8>| {
        let st = st.clone();
        async move {
            let mut rb = Request::builder()
                .method("PUT")
                .uri("/v1/pcv:op/code")
                .header(header::CONTENT_TYPE, ct);
            if let Some(im) = im {
                rb = rb.header(header::IF_MATCH, im);
            }
            send(&st, rb.body(Body::from(body)).unwrap()).await
        }
    };

    // If-Match against a non-matching ETag → 412 precondition failed. MOD-E1: the
    // code is `precondition-failed` (pairs with 412), not `conflict` (409).
    let (s, _, body) = put_code("application/wasm", Some("\"deadbeef\""), demo.clone()).await;
    assert_eq!(s, StatusCode::PRECONDITION_FAILED);
    assert!(
        String::from_utf8_lossy(&body).contains("precondition-failed"),
        "{}",
        String::from_utf8_lossy(&body)
    );

    // Invalid component bytes → 400 invalid-component.
    let (s, _, body) = put_code("application/wasm", None, b"not a component".to_vec()).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(String::from_utf8_lossy(&body).contains("invalid-component"));

    // A component importing a forbidden interface → 403 disallowed-import.
    if let Some(net) = read_artifact(NET) {
        let (s, _, body) = put_code("application/wasm", None, net).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        assert!(String::from_utf8_lossy(&body).contains("disallowed-import"));
    } else {
        crate::require_artifact::missing(crate::require_artifact::Artifact::Demo, "netizen.wasm");
    }
}

#[tokio::test]
async fn wasm_proposal_surface_is_pinned() {
    // ADR-0082: the engine's accepted wasm feature set is pinned explicitly —
    // an upload using a proposal the host has not decided to support (gc,
    // typed function references, exception handling) is refused at deploy
    // validation as `invalid-component`, exactly like a malformed component.
    // Wasmtime 46/47 flipped these proposals ON by default; without the pin
    // this test deploys all three probes 201 and the untrusted-upload surface
    // silently tracks upstream defaults.
    let st = fresh_state();
    let probes: [(&str, &str); 4] = [
        (
            "gc",
            "(component (core module (func (result anyref) unreachable)))",
        ),
        (
            "function-references",
            "(component (core module (type $t (func)) (func (result (ref null $t)) unreachable)))",
        ),
        (
            "exception-handling",
            "(component (core module (tag (param i32))))",
        ),
        // Wasmtime 49 flipped wide-arithmetic ON by default.
        (
            "wide-arithmetic",
            "(component (core module (func (result i64 i64) i64.const 0 i64.const 0 i64.const 0 i64.const 0 i64.add128)))",
        ),
    ];
    for (proposal, wat_src) in probes {
        let bytes = wat::parse_str(wat_src).expect(proposal);
        let (s, body) = upload(
            &st,
            "verb=pinprobe:x",
            Some("application/wasm"),
            &bytes,
        )
        .await;
        assert_eq!(
            s,
            StatusCode::BAD_REQUEST,
            "a component using the {proposal} proposal must be refused, got {s}: {body}"
        );
        assert!(
            body.contains("invalid-component"),
            "{proposal} refusal should be invalid-component: {body}"
        );
    }
}

#[tokio::test]
async fn granted_memory_above_pool_slot_is_usable() {
    // A verb deployed with `?mem_mb=` above the pooling allocator's per-slot
    // reservation must actually be able to USE its grant. Before the fix the
    // slot was hard-coded at 128 MiB while the advertised ceiling
    // (RESTACT_MAX_VERB_MEMORY_MB) defaults to 512 MiB — the deploy accepted
    // `mem_mb=256` and the limiter allowed the growth, but the pool refused it,
    // so the guest's allocation trapped inside the granted budget.
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state();
    // fuel=2G: zeroing the 200 MiB buffer costs ~200M fuel by itself now that
    // bulk-memory fuel is size-proportional (wasmtime 46) — this test probes
    // the MEMORY grant, so give it fuel headroom well inside the 100G ceiling.
    deploy_demo(&st, "verb=mem:grow&mem_mb=256&fuel=2000000000", &demo).await;

    // 200 MiB: inside the 256 MiB grant, above the former 128 MiB slot.
    let (s, body) = post(&st, "/v1/mem:grow", b"grow 200").await;
    assert_eq!(s, StatusCode::OK, "grow 200 under mem_mb=256 failed: {body}");
    assert_eq!(body, (200usize * 1024 * 1024).to_string());
}

#[tokio::test]
async fn async_operation_surfaces_verb_error() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=ae:run", &demo).await;

    // An async action whose verb fails records the mapped problem as the
    // operation's `error` field (the Ok(Err(e)) background branch).
    let req = Request::builder()
        .method("POST")
        .uri("/v1/ae:run")
        .header("prefer", "respond-async")
        .body(Body::from(&b"grow 100"[..]))
        .unwrap();
    let (s, h, _) = send(&st, req).await;
    assert_eq!(s, StatusCode::ACCEPTED);
    let loc = h
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    let mut body = String::new();
    for _ in 0..100 {
        let (_, b) = get(&st, &loc).await;
        if b.contains("\"done\":true") {
            body = b;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        body.contains("\"error\""),
        "operation should carry an error: {body}"
    );
    assert!(body.contains("memory-limit"), "{body}");
}

#[tokio::test]
async fn js_meta_compose_interface_and_source_replace() {
    let st = match js_state() {
        Some(s) => s,
        None => return,
    };
    // A JS verb granted compose (calls=…) advertises the compose interface in its
    // descriptor (the source-verb capability-manifest branch).
    let (s, _) = upload_src(
        &st,
        "verb=jm:op&kind=action&calls=hello:greet&lang=text/javascript",
        "text/javascript",
        "function invoke(i){ return compose(\"hello:greet\", i); }",
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let (_, body) = get(&st, "/v1/jm:op/meta").await;
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    let ifaces = v["verb"]["capabilities"]["interfaces"].as_array().unwrap();
    assert!(
        ifaces.iter().any(|i| i == "rest-act:plugin/compose"),
        "{body}"
    );

    // PUT :code with new JS source replaces it (source-replace branch → 204).
    let (s, _, _) = send(
        &st,
        Request::builder()
            .method("PUT")
            .uri("/v1/jm:op/code")
            .header(header::CONTENT_TYPE, "text/javascript")
            .body(Body::from(&b"function invoke(i){ return \"v2:\"+i; }"[..]))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (_, b) = post(&st, "/v1/jm:op", b"x").await;
    assert!(b.contains("v2:x"), "{b}");

    // PUT :code with broken JS source → 422 invalid-source.
    let (s, _, body) = send(
        &st,
        Request::builder()
            .method("PUT")
            .uri("/v1/jm:op/code")
            .header(header::CONTENT_TYPE, "text/javascript")
            .body(Body::from(&b"function invoke(i){ return "[..]))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(String::from_utf8_lossy(&body).contains("invalid-source"));
}

// ---- small helpers used above -------------------------------------------

fn put_json(uri: &str, body: &[u8]) -> Request<Body> {
    Request::builder()
        .method("PUT")
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_vec()))
        .unwrap()
}

async fn send_method(state: &Arc<AppState>, method: &str, uri: &str) -> (StatusCode, String) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    let (s, _, b) = send(state, req).await;
    (s, String::from_utf8_lossy(&b).to_string())
}

// =========================================================================
// Pure helpers in the crate root (directly unit-tested)
// =========================================================================

#[test]
fn env_u64_falls_back_to_default() {
    // An unset key → the default; we don't mutate the env (other tests race).
    assert_eq!(
        crate::env_u64("RESTACT_DEFINITELY_UNSET_KEY_XYZ", 4242),
        4242
    );
}

#[test]
fn parse_kind_defaults_to_action() {
    use crate::wasm_exec::VerbKind;
    assert_eq!(crate::parse_kind(Some("function")), VerbKind::Function);
    assert_eq!(crate::parse_kind(Some("action")), VerbKind::Action);
    assert_eq!(crate::parse_kind(None), VerbKind::Action);
    assert_eq!(crate::parse_kind(Some("bogus")), VerbKind::Action);
}

#[test]
fn operation_json_renders_done_result_and_error() {
    // Pending operation.
    let op = crate::OperationView::default();
    let v = crate::operation_json("op-1", &op);
    assert_eq!(v["name"], "operations/op-1");
    assert_eq!(v["done"], false);
    assert!(v.get("result").is_none() && v.get("error").is_none());

    // Completed with a result.
    let op = crate::OperationView {
        done: true,
        result: Some(b"hi".to_vec()),
        ..Default::default()
    };
    let v = crate::operation_json("op-2", &op);
    assert_eq!(v["done"], true);
    assert_eq!(v["result"], "hi");

    // Completed with an error.
    let op = crate::OperationView {
        done: true,
        error: Some(serde_json::json!({"restact_code": "trap"})),
        ..Default::default()
    };
    let v = crate::operation_json("op-3", &op);
    assert_eq!(v["error"]["restact_code"], "trap");
}

/// POST a source script under `query` with the language's media type.
async fn upload_src(
    state: &Arc<AppState>,
    query: &str,
    media: &str,
    src: &str,
) -> (StatusCode, String) {
    upload(state, query, Some(media), src.as_bytes()).await
}

// =========================================================================
// Bootstrap wiring (covers bootstrap.rs end to end)
// =========================================================================

#[tokio::test]
async fn bootstrap_demo_and_docs_seed_and_render() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state();
    // bootstrap_demo deploys demo:run (-> demo:other) and demo:other.
    let demo_path = artifact(DEMO);
    crate::bootstrap::bootstrap_demo(&st, demo_path.to_str().unwrap()).expect("bootstrap demo");
    let (s, _) = post(&st, "/v1/demo:run", b"echo seeded").await;
    assert_eq!(s, StatusCode::OK);
    let _ = demo; // keep artifact gate above

    // bootstrap_docs seeds docs/*.md as object data and deploys docs:renderHTML.
    let render = artifact("examples/render-html/target/wasm32-wasip1/release/render_html.wasm");
    let pdf = artifact("examples/render-pdf/target/wasm32-wasip1/release/render_pdf.wasm");
    let docs = artifact("scripts/fixtures/docs");
    if render.exists() {
        crate::bootstrap::bootstrap_docs(
            &st,
            docs.to_str().unwrap(),
            render.to_str().unwrap(),
            pdf.to_str().unwrap(),
        );
        // A seeded doc is readable as the noun and renderable through the verb.
        let (s, b) = get(&st, "/v1/docs/render-sample").await;
        assert_eq!(s, StatusCode::OK, "fixture doc must be seeded: {b}");
        assert!(b.contains("document"), "{b}");
        let (s, h, body) = send(
            &st,
            Request::builder()
                .method("GET")
                .uri("/v1/docs/render-sample:renderHTML")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let ct = h.get(header::CONTENT_TYPE).unwrap().to_str().unwrap();
        assert!(ct.starts_with("text/html"), "content-type {ct}");
        // Hardening headers on attacker-influenced rendered HTML.
        assert_eq!(h.get("x-content-type-options").unwrap(), "nosniff");
        assert!(h.contains_key("content-security-policy"));
        assert!(String::from_utf8_lossy(&body).contains("<h1"));
    } else {
        crate::require_artifact::missing(crate::require_artifact::Artifact::Demo, "render_html.wasm");
    }
}

// =========================================================================
// JavaScript scripting tier (ADR-0024)
// =========================================================================

/// A fresh state with the JS runner registered + the JS examples bootstrapped.
/// Returns `None` (skip) when the runner artifact is absent.
fn js_state() -> Option<Arc<AppState>> {
    if !artifact(JS_RUNNER).exists() {
        crate::require_artifact::missing(crate::require_artifact::Artifact::Js, "js-runner");
        return None;
    }
    let st = fresh_state();
    crate::bootstrap::bootstrap_js_runner(&st, artifact(JS_RUNNER).to_str().unwrap());
    let site_examples = artifact("site/examples");
    crate::bootstrap::bootstrap_js_examples(&st, site_examples.to_str().unwrap());
    Some(st)
}

/// Like [`js_state`] but with HS256 bearer auth enabled, so a real principal can
/// be threaded into a JS verb's `caller.*` (ADR-0027).
fn js_auth_state() -> Option<Arc<AppState>> {
    if !artifact(JS_RUNNER).exists() {
        crate::require_artifact::missing(crate::require_artifact::Artifact::Js, "js-runner");
        return None;
    }
    let store = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("exec");
    let st = mk_state(
        Arc::new(exec),
        Some(TEST_SECRET.to_vec()),
        Default::default(),
    );
    crate::bootstrap::bootstrap_js_runner(&st, artifact(JS_RUNNER).to_str().unwrap());
    Some(st)
}

/// Like `js_auth_state`, with the executor in ATOMIC-INVOCATION mode (ADR-0046)
/// via the test seam — no process-env mutation (which would race parallel tests).
fn js_atomic_state() -> Option<Arc<AppState>> {
    if !artifact(JS_RUNNER).exists() {
        crate::require_artifact::missing(crate::require_artifact::Artifact::Js, "js-runner");
        return None;
    }
    let store = Arc::new(MemStore::new());
    let mut exec = WasmtimeExecutor::new(store).expect("exec");
    exec.set_atomic_invocation(true);
    let st = mk_state(
        Arc::new(exec),
        Some(TEST_SECRET.to_vec()),
        Default::default(),
    );
    crate::bootstrap::bootstrap_js_runner(&st, artifact(JS_RUNNER).to_str().unwrap());
    Some(st)
}

/// Like `js_atomic_state`, ALSO with prefix-policy inheritance + the
/// governed-creation gate on (ADR-0085), via the executor + `AppState` test
/// seams (no process-env mutation, which would race parallel tests).
fn js_atomic_governed_state() -> Option<Arc<AppState>> {
    if !artifact(JS_RUNNER).exists() {
        crate::require_artifact::missing(crate::require_artifact::Artifact::Js, "js-runner");
        return None;
    }
    let store = Arc::new(MemStore::new());
    let mut exec = WasmtimeExecutor::new(store).expect("exec");
    exec.set_atomic_invocation(true);
    exec.set_policy_inheritance(true);
    exec.set_governed_creation(true);
    let mut st = mk_state(
        Arc::new(exec),
        Some(TEST_SECRET.to_vec()),
        Default::default(),
    );
    crate::bootstrap::bootstrap_js_runner(&st, artifact(JS_RUNNER).to_str().unwrap());
    let s = Arc::get_mut(&mut st).expect("sole owner (bootstrap took no second ref)");
    s.policy_inheritance = true;
    s.governed_creation = true;
    Some(st)
}

/// Like `js_auth_state` (conditional consistency, the default — NOT atomic),
/// with prefix-policy inheritance + the governed-creation gate on (ADR-0085).
fn js_governed_state() -> Option<Arc<AppState>> {
    if !artifact(JS_RUNNER).exists() {
        crate::require_artifact::missing(crate::require_artifact::Artifact::Js, "js-runner");
        return None;
    }
    let store = Arc::new(MemStore::new());
    let mut exec = WasmtimeExecutor::new(store).expect("exec");
    exec.set_policy_inheritance(true);
    exec.set_governed_creation(true);
    let mut st = mk_state(
        Arc::new(exec),
        Some(TEST_SECRET.to_vec()),
        Default::default(),
    );
    crate::bootstrap::bootstrap_js_runner(&st, artifact(JS_RUNNER).to_str().unwrap());
    let s = Arc::get_mut(&mut st).expect("sole owner (bootstrap took no second ref)");
    s.policy_inheritance = true;
    s.governed_creation = true;
    Some(st)
}

#[tokio::test]
async fn js_tier_discovery_and_invocation() {
    let st = match js_state() {
        Some(s) => s,
        None => return,
    };
    // Discovery advertises the source-languages feature + text/javascript.
    let (_, body) = get(&st, "/.well-known/restact").await;
    assert!(body.contains("source-languages"), "{body}");
    assert!(body.contains("text/javascript"));

    // The bootstrapped hello greets.
    let (s, b) = get(&st, "/v1/hello:greet?input=Ada").await;
    assert_eq!(s, StatusCode::OK);
    assert!(b.contains("Hello, Ada!"), "{b}");

    // The bootstrapped whoami playground example (ADR-0027) — anonymous here.
    let (s, b) = get(&st, "/v1/whoami:me").await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        b.contains("\"anonymous\":true") && b.contains("\"subject\":null"),
        "whoami: {b}"
    );

    // Deploy + invoke a JS function.
    let (s, _) = upload_src(
        &st,
        "verb=jst:echo&kind=function&lang=text/javascript",
        "text/javascript",
        "function invoke(i){return \"js:\"+i;}",
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let (s, b) = get(&st, "/v1/jst:echo?input=hey").await;
    assert_eq!(s, StatusCode::OK);
    assert!(b.contains("js:hey"), "{b}");

    // GET :code negotiates: default is the JS source; Accept: application/wasm
    // returns the shared runner component.
    let (s, h, _) = send(
        &st,
        Request::builder()
            .method("GET")
            .uri("/v1/jst:echo/code")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(h
        .get(header::CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap()
        .contains("text/javascript"));
    let (_, h, _) = send(
        &st,
        Request::builder()
            .method("GET")
            .uri("/v1/jst:echo/code")
            .header(header::ACCEPT, "application/wasm")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert!(h
        .get(header::CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap()
        .contains("application/wasm"));
}

#[tokio::test]
async fn js_tier_errors_and_bounds() {
    let st = match js_state() {
        Some(s) => s,
        None => return,
    };
    // A throwing script deploys (compile-only check) then fails at invoke.
    let (s, _) = upload_src(
        &st,
        "verb=jst:boom&kind=function&lang=text/javascript",
        "text/javascript",
        "function invoke(){throw new Error(\"boom\");}",
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let (_, b) = get(&st, "/v1/jst:boom?input=x").await;
    assert!(b.contains("script-error"), "{b}");

    // A syntax error is rejected at upload → 422 invalid-source.
    let (s, b) = upload_src(
        &st,
        "verb=jst:broken&kind=function&lang=text/javascript",
        "text/javascript",
        "function invoke(x){ return ",
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(b.contains("invalid-source"), "{b}");

    // Capability gating: an undeclared compose target → 403 not-declared.
    let (s, _) = upload_src(
        &st,
        "verb=jc:nocall&kind=action&lang=text/javascript",
        "text/javascript",
        "function invoke(i){ return compose(\"jst:echo\", i); }",
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let (s, b) = post(&st, "/v1/jc:nocall", b"x").await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert!(b.contains("not-declared"), "{b}");

    // object=deny withholds the data capability → 403 forbidden.
    let (s, _) = upload_src(
        &st,
        "verb=jo:noobj&kind=action&object=deny&lang=text/javascript",
        "text/javascript",
        "function invoke(i){ obj.set(\"k\",\"v\"); return \"ok\"; }",
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let (s, b) = post(&st, "/v1/jo:noobj", b"x").await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert!(b.contains("forbidden"), "{b}");
}

#[tokio::test]
async fn js_data_properties_shared_instance_final() {
    let st = match js_state() {
        Some(s) => s,
        None => return,
    };
    let counter = match std::fs::read_to_string(artifact("site/examples/counter.js")) {
        Ok(c) => c,
        Err(_) => return,
    };
    let q = "kind=action&lang=text/javascript";

    // shared: one count across all {id} instances.
    let (s, _) = upload_src(
        &st,
        &format!("verb=dp/{{id}}:bump&{q}"),
        "text/javascript",
        &counter,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let (s, _, _) = send(
        &st,
        put_json(
            "/v1/dp/{id}:bump/props",
            br#"[{"name":"count","scope":"shared"}]"#,
        ),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (_, b) = post(&st, "/v1/dp/1:bump", b"").await;
    assert!(b.contains("\"count\":1"), "{b}");
    let (_, b) = post(&st, "/v1/dp/2:bump", b"").await;
    assert!(b.contains("\"count\":2"), "shared across ids: {b}");

    // instance (undeclared): independent per id.
    let (s, _) = upload_src(
        &st,
        &format!("verb=dpi/{{id}}:bump&{q}"),
        "text/javascript",
        &counter,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let (_, b) = post(&st, "/v1/dpi/1:bump", b"").await;
    assert!(b.contains("\"count\":1"), "{b}");
    let (_, b) = post(&st, "/v1/dpi/2:bump", b"").await;
    assert!(b.contains("\"count\":1"), "independent: {b}");

    // final: a second write to a write-once property → 409.
    let (s, _) = upload_src(
        &st,
        &format!("verb=dpf/{{id}}:bump&{q}"),
        "text/javascript",
        &counter,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let (s, _, _) = send(
        &st,
        put_json(
            "/v1/dpf/{id}:bump/props",
            br#"[{"name":"count","final":true}]"#,
        ),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _) = post(&st, "/v1/dpf/3:bump", b"").await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = post(&st, "/v1/dpf/3:bump", b"").await;
    assert_eq!(s, StatusCode::CONFLICT);
}

// =========================================================================
// ADR-0095 part 4 (T24b.73): js-runner llm.complete, real-guest conformance
// =========================================================================
//
// T24b.71's own module doc (`host/src/llm.rs`) named the gap this section
// closes: "nothing yet proves granted_llm/effective.llm reaches
// llm::Host::complete from a real wasm guest invocation." Every test below
// drives a REAL deployed js-runner verb over the real HTTP surface — never
// the pure `llm::complete`/`llm_refusal` unit tests `llm.rs`/`wasm_exec.rs`
// already carry (those stay as they were; this is the missing outer layer).
//
// ---- item (b), the deploy-time question, answered honestly ----
//
// ADR-0095 D4.1's second clause ("deploy rejects (400) a function whose
// world imports llm") is implemented for a WASM COMPONENT verb
// (`deploy_refuses_function_importing_llm_six_cells` above) because "the
// world imports llm" is a per-component, compile-time fact there. For a
// SOURCE-LANGUAGE (js/py) verb it is NOT: every script verb of a language
// shares ONE runner, and from this task on that runner's own world is the
// superset (`plugin-object-compose-event-llm`) for EVERY verb of that
// language — function, view, and action alike, regardless of what that
// verb's own source does. `deploy_source`'s own scope note
// (`host/src/wasm_exec/deploy.rs`, at `validate_function_llm_purity` and
// again at the `deploy_source` call site) says explicitly why mirroring the
// wasm-component check there would be wrong: it "would refuse EVERY
// function-kind script verb outright rather than only ones that actually
// import it." The only other per-deploy signal, `grant_llm`, defaults to
// true (`p.llm.as_deref() != Some("deny")`, `management.rs`) — the SAME
// opt-out convention `grant_compose`/`grant_data`/`grant_event` already use
// — so keying a deploy-time refusal off IT would 400 every ordinary
// function/view js verb deploy in the ecosystem the moment this pin is
// bumped, unless every existing caller learned to pass `&llm=deny` first.
// That is a correctness regression (it breaks view verbs, which are
// ubiquitous), not a D4 compliance gain, so this task does NOT add a
// deploy-time refusal for source verbs — ADR-0095 amendment item 9 records
// this split as intentional, not a gap: the deploy-time (400) half of D4.1
// is a wasm-component-only mechanism by construction.
//
// What D4.1's RUNTIME half requires — and what IS implemented and verified
// below, from a real guest — is: a source `function`/`view` calling
// `llm.complete` refuses `forbidden-side-effect` (D4.1's own code), not the
// generic not-granted `forbidden`. Fix round 1 (I-1) moved `llm_refusal`'s
// `kind == Function` arm AHEAD of its `!granted` arm precisely so this
// holds — `source_granted_llm` (deploy.rs) STILL never grants a
// `function`-kind source verb `llm` (the T24b.71 coordinator ruling pinned
// by
// `deploy_source_never_grants_llm_to_a_function_even_if_the_runner_declares_it`,
// untouched by this fix), but the purity arm now fires before that grant
// is even consulted, so the code a caller observes is `forbidden-side-effect`
// regardless of what the grant computation decided. (An earlier revision of
// this section asserted the opposite — that the observed code is the
// generic `forbidden`, and that getting `forbidden-side-effect` here would
// require revising the T24b.71 ruling. Both claims were tested and found
// false: moving the arm order is sufficient, `source_granted_llm` is
// untouched, and the review that caught this verified the fix by running
// it, not by re-reading the code.) The user-visible effect now matches the
// six-cell wasm test's two refusing cells exactly — same code, same phase
// (403, before any dispatch) — not merely "in effect" as an earlier
// revision of this comment hedged.

const LLM_JS_CONN: &str = "ws/1/connectors/anthropic";
const LLM_JS_SECRET: &str = "ws/1/secrets/key";
const LLM_JS_MOUNT: &str = "ws/{ws}/secrets/{name}";
const LLM_JS_CREDENTIAL: &str = "sk-ant-http-test-credential-0123456789";
const LLM_JS_BUDGET: &str = "ws/1/budget";

/// A tiny loopback HTTP stub mirroring `llm.rs`'s own `Listener` test fixture
/// (duplicated, not shared — sibling private test modules, no common exposed
/// seam, and it is a handful of lines).
struct LlmStub {
    addr: std::net::SocketAddr,
    seen: Arc<std::sync::Mutex<Vec<String>>>,
    handle: Option<std::thread::JoinHandle<()>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
}
impl LlmStub {
    /// Fix round 1 (I-3/m-4): loops accepting connections instead of
    /// serving exactly one and exiting. Before this fix a SECOND outbound
    /// call from a refused frame could never be observed even if it had
    /// actually reached the network — the listener's own accept loop had
    /// already ended after the first request — so `stub.requests().len() ==
    /// 1`/`.is_empty()` assertions elsewhere in this file proved less than
    /// they claimed (a passing "zero/one extra request" check was
    /// indistinguishable from "the stub stopped listening", not just from
    /// "the refusal fired"). Now the stub keeps accepting until [`Drop`]
    /// signals `stop` and sends one more connection to unblock the final
    /// `accept()`, so a real second request — if the refusal under test were
    /// ever bypassed — WOULD be recorded.
    fn start(reply: Vec<u8>) -> Self {
        use std::io::{Read, Write};
        use std::net::ToSocketAddrs as _;
        let bind_to = "localhost:0"
            .to_socket_addrs()
            .expect("resolve")
            .next()
            .expect("addr");
        let listener = std::net::TcpListener::bind(bind_to).expect("bind loopback");
        let addr = listener.local_addr().expect("addr");
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (seen_w, stop_w) = (seen.clone(), stop.clone());
        let handle = std::thread::spawn(move || loop {
            let Ok((mut sock, _)) = listener.accept() else {
                break;
            };
            if stop_w.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            let mut received: Vec<u8> = Vec::new();
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let text = String::from_utf8_lossy(&received);
                let want = text.find("\r\n\r\n").map(|header_end| {
                    let body_start = header_end + 4;
                    let len: usize = text
                        .lines()
                        .find_map(|l| {
                            l.strip_prefix("Content-Length:")
                                .or(l.strip_prefix("content-length:"))
                        })
                        .and_then(|v| v.trim().parse().ok())
                        .unwrap_or(0);
                    body_start + len
                });
                if let Some(want) = want {
                    if received.len() >= want {
                        break;
                    }
                }
                match sock.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => received.extend_from_slice(&buf[..n]),
                    Err(_) => break,
                }
            }
            if !received.is_empty() {
                seen_w
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(String::from_utf8_lossy(&received).to_string());
                let _ = sock.write_all(&reply);
                let _ = sock.flush();
            }
        });
        Self {
            addr,
            seen,
            handle: Some(handle),
            stop,
        }
    }
    fn port(&self) -> u16 {
        self.addr.port()
    }
    fn requests(&self) -> Vec<String> {
        self.seen.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}
impl Drop for LlmStub {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        // Unblock the accept loop's final blocking `accept()` — a connection
        // with nothing sent is dropped by the loop's `stop` check before it
        // ever tries to read, so it is never recorded as a request.
        let _ = std::net::TcpStream::connect(self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn llm_ok_reply(body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// A minimal `SecretsBackend` resolving exactly the ONE key `llm.complete`'s
/// splice needs — `llm.rs`'s own `FakeSecretsBackend`, duplicated for the
/// same "no shared test seam across sibling private modules" reason as
/// `LlmStub` above.
struct LlmFakeSecretsBackend {
    key: String,
    value: Vec<u8>,
}
impl crate::secrets::SecretsBackend for LlmFakeSecretsBackend {
    fn put(&self, _key: &str, _value: &[u8]) -> std::io::Result<crate::secrets::SecretMeta> {
        unreachable!("the splice never writes")
    }
    fn meta(&self, _key: &str) -> std::io::Result<Option<crate::secrets::SecretMeta>> {
        Ok(None)
    }
    fn delete(&self, _key: &str) -> std::io::Result<()> {
        Ok(())
    }
    fn resolve(&self, key: &str) -> std::io::Result<Option<zeroize::Zeroizing<Vec<u8>>>> {
        if key == self.key {
            Ok(Some(zeroize::Zeroizing::new(self.value.clone())))
        } else {
            Ok(None)
        }
    }
    fn ping(&self) -> std::io::Result<()> {
        Ok(())
    }
    fn label(&self) -> &'static str {
        "fake(http-llm-test)"
    }
}

fn llm_connector_attrs(port: u16) -> std::collections::BTreeMap<String, String> {
    let mut m = std::collections::BTreeMap::new();
    m.insert("$owner".to_string(), "alice".to_string());
    m.insert(
        "$policy".to_string(),
        r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#.to_string(),
    );
    m.insert("kind".to_string(), "llm".to_string());
    m.insert("provider".to_string(), "anthropic-messages/v1".to_string());
    m.insert(
        "destination".to_string(),
        format!(r#"{{"host":"localhost","port":"{port}","tls":"required"}}"#),
    );
    m.insert("secretRefs".to_string(), format!(r#"["{LLM_JS_SECRET}"]"#));
    m.insert(
        "models".to_string(),
        // Fix round 1 (I-6): `claude-3-opus` added to `allowed` so a test can
        // pass an EXPLICIT `model` distinct from `default` and prove it was
        // not just silently ignored/defaulted.
        r#"{"default":"claude-3-5-sonnet","allowed":["claude-3-5-sonnet","claude-3-opus"]}"#
            .to_string(),
    );
    // Fix round 1 (I-2): `adr-0095-typed-connectors-impl` @ 943490c (rebased
    // onto here) refuses a connector with no `budget` member at all
    // (`BUDGET_UNCONFIGURED`, D2 admission check) before it ever reaches the
    // stub — a budget-less connector fixture would 422 on merge. Shape
    // matches T24b.72's own `llm_connector`/`budget_state` test fixtures
    // (`llm.rs`) exactly, so T24b.74 needs no second fixture pass.
    m.insert("budget".to_string(), LLM_JS_BUDGET.to_string());
    m
}

/// [`llm_connector_attrs`]'s paired `<LLM_JS_BUDGET>/state` — alice-owned
/// (B1 owner-equality with the connector), owner-only `write`/`delete`
/// (`budget-ungoverned` otherwise), and the §8 `totals` envelope
/// (`periodStart`/`nextLedgerSeq`, no ceilings configured) — the same shape
/// `budget.rs`'s own `base_totals`/`seed_state` test fixtures use. At this
/// rev (943490c) only PRESENCE is checked (`resolve_budget`'s D2
/// admission gate); T24b.74 is where the real resolve runs against it.
fn llm_budget_state_attrs() -> std::collections::BTreeMap<String, String> {
    let mut m = std::collections::BTreeMap::new();
    m.insert("$owner".to_string(), "alice".to_string());
    m.insert(
        "$policy".to_string(),
        r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#.to_string(),
    );
    m.insert(
        "totals".to_string(),
        r#"{"periodStart":"0","nextLedgerSeq":"1"}"#.to_string(),
    );
    m
}

fn llm_secret_attrs() -> std::collections::BTreeMap<String, String> {
    let mut m = std::collections::BTreeMap::new();
    m.insert("$owner".to_string(), "alice".to_string());
    m.insert(
        "$policy".to_string(),
        r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#.to_string(),
    );
    m.insert("connectors".to_string(), format!(r#"["{LLM_JS_CONN}"]"#));
    m
}

fn llm_egress_config() -> crate::egress::EgressConfig {
    crate::egress::EgressConfig {
        allow: vec![crate::egress::AllowEntry {
            host: "localhost".into(),
            wildcard: false,
            port: None,
            loopback: true,
        }],
        allow_loopback: true,
        connector_prefix: "ws/{ws}/connectors".to_string(),
        ceilings: crate::egress::EgressCeilings::default(),
        inflight: tokio::sync::Semaphore::new(8),
        force_tls_for_test: false,
    }
}

/// An HS256-auth, JS-tier state with a REAL `llm` connector wired end to
/// end: the (bumped, `llm`-importing) js-runner registered, the connector +
/// its secret seeded, the secrets mount/backend and egress config set via
/// the executor's own test seams (`set_egress_config`/
/// `set_secrets_mount_pattern`/`set_secrets_backend` — no process-env
/// mutation, which would race parallel tests), mirroring `js_auth_state`
/// and `llm.rs`'s own `executor_with` combined.
/// Fix round 1 (I-8): the ADR-0095 part 4 conformance tests below silently
/// skipped wherever the js-runner artifact was not built (`postgres`'s
/// `cargo test -p restactd --features postgres` builds none). CI's
/// `host-tests` step builds it first. A CI leg that
/// opts in (`RESTACT_REQUIRE_JS=1`, the SAME env var
/// `spike-smoke.sh`/`conformance-test.sh` already use for this exact
/// purpose) gets a hard failure instead of a silent skip when the artifact
/// is missing, so a broken runner build can no longer look like a passing
/// leg. Returns `true` (skip) only when NOT required.
fn require_js_or_skip(reason: &str) -> bool {
    if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
        panic!("RESTACT_REQUIRE_JS=1 but {reason}");
    }
    eprintln!("  (skip) {reason}");
    true
}

fn js_llm_state(port: u16) -> Option<Arc<AppState>> {
    if !artifact(JS_RUNNER).exists() {
        require_js_or_skip("js-runner unavailable (ADR-0095 part 4 conformance)");
        return None;
    }
    let store = Arc::new(MemStore::new());
    crate::store::Store::put_attrs(store.as_ref(), LLM_JS_CONN, &llm_connector_attrs(port))
        .expect("seed connector");
    crate::store::Store::put_attrs(store.as_ref(), LLM_JS_SECRET, &llm_secret_attrs())
        .expect("seed secret");
    crate::store::Store::put_attrs(
        store.as_ref(),
        &format!("{LLM_JS_BUDGET}/state"),
        &llm_budget_state_attrs(),
    )
    .expect("seed budget state");
    let mut exec = WasmtimeExecutor::new(store).expect("exec");
    exec.set_secrets_mount_pattern(Some(LLM_JS_MOUNT.to_string()));
    exec.set_secrets_backend(Arc::new(LlmFakeSecretsBackend {
        key: LLM_JS_SECRET.to_string(),
        value: LLM_JS_CREDENTIAL.as_bytes().to_vec(),
    }));
    exec.set_egress_config(Arc::new(llm_egress_config()));
    let st = mk_state(
        Arc::new(exec),
        Some(TEST_SECRET.to_vec()),
        Default::default(),
    );
    crate::bootstrap::bootstrap_js_runner(&st, artifact(JS_RUNNER).to_str().unwrap());
    Some(st)
}

/// (a) THE proof: a deployed `action` js verb calling `llm.complete` reaches
/// the REAL `anthropic-messages/v1` dispatch — `granted_llm`/`effective.llm`
/// really do reach `llm::Host::complete` from a real compiled-from-JS wasm
/// guest, not just the pure unit tests. Also: the SAME verb shape, deployed
/// with the grant explicitly withheld (`&llm=deny`), refuses `forbidden`
/// before ever reaching the stub.
///
/// Fix round 1 (I-6): the guest script passes ALL SIX `completion-request`
/// members (`connector`, `messages`, and — new here — `system`, `model`
/// (an EXPLICIT non-default value), `maxOutputTokens`, `temperature`), and
/// the assertions below inspect the stub's RECEIVED wire body for each of
/// the five that cross onto the wire (`connector` selects the destination,
/// it is never itself sent). Mutation M5 (the review) showed the
/// guest→crate leg of `system`/`temperature` could be silently dropped
/// (`wasm_exec.rs`'s conversion hardcoded to `None`) with all 41 tests
/// green — nothing sent a non-default value from a real guest to notice.
/// This closes that: dropping any one of these five members' guest→wire
/// plumbing must now fail this test.
#[tokio::test]
async fn js_action_verb_completes_a_real_llm_call_and_refuses_when_ungranted() {
    let stub = LlmStub::start(llm_ok_reply(
        r#"{"content":[{"type":"text","text":"hello from js"}],"model":"claude-3-5-sonnet",
            "stop_reason":"end_turn","usage":{"input_tokens":5,"output_tokens":3}}"#,
    ));
    let st = match js_llm_state(stub.port()) {
        Some(s) => s,
        None => return,
    };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let src = r#"function invoke(i) {
        const r = llm.complete({
            connector: "ws/1/connectors/anthropic",
            messages: [{role: "user", content: "hi"}],
            system: "you are a terse assistant",
            model: "claude-3-opus",
            maxOutputTokens: 321,
            temperature: 0.25
        });
        return JSON.stringify(r);
    }"#;
    let (s, body) = upload_src_as(
        &st,
        "verb=llm/js:granted&kind=action&lang=text/javascript",
        &alice,
        "text/javascript",
        src,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let (s, b) = post_as(&st, "/v1/llm/js:granted", &alice, b"").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b.contains("hello from js"), "{b}");
    assert!(b.contains(r#""stopReason":"end""#), "{b}");
    assert!(b.contains(r#""model":"claude-3-5-sonnet""#), "{b}");
    assert!(b.contains(r#""inputTokens":5"#), "{b}");
    assert!(b.contains(r#""outputTokens":3"#), "{b}");
    assert!(b.contains(r#""meterTier":0"#), "{b}");
    assert!(b.contains(r#""estimatedUsdMicros":null"#), "{b}");
    let reqs = stub.requests();
    assert_eq!(reqs.len(), 1, "{reqs:?}");
    assert!(reqs[0].starts_with("POST /v1/messages"), "{}", reqs[0]);
    assert!(
        reqs[0]
            .to_ascii_lowercase()
            .contains(&format!("x-api-key: {LLM_JS_CREDENTIAL}").to_lowercase()),
        "the spliced credential must reach the stub: {}",
        reqs[0]
    );
    // I-6: the wire body the stub RECEIVED carries every guest-supplied
    // member that has a wire representation — `connector` picks the
    // destination and is never itself sent. Each of these five, dropped
    // independently anywhere in the guest→WIT→crate→wire chain, must kill
    // this test.
    assert!(
        reqs[0].contains(r#""model":"claude-3-opus""#),
        "model not on the wire: {}",
        reqs[0]
    );
    assert!(
        reqs[0].contains(r#""system":"you are a terse assistant""#),
        "system not on the wire: {}",
        reqs[0]
    );
    assert!(
        reqs[0].contains(r#""temperature":0.25"#),
        "temperature not on the wire: {}",
        reqs[0]
    );
    assert!(
        reqs[0].contains(r#""max_tokens":321"#),
        "max_tokens not on the wire: {}",
        reqs[0]
    );
    // `serde_json`'s default `Map` (no `preserve_order` feature) serializes
    // OBJECT keys alphabetically, so `{role, content}` per message lands as
    // `content` before `role` on the wire — assert on presence, not on an
    // exact adjacent-key literal that would break if that feature or the
    // field order in `build_anthropic_request` ever changes.
    assert!(
        reqs[0].contains(r#""role":"user""#),
        "message role not on the wire: {}",
        reqs[0]
    );
    assert!(
        reqs[0].contains(r#""content":"hi""#),
        "message content not on the wire: {}",
        reqs[0]
    );

    // The grant withheld at deploy time (`&llm=deny`) — the SAME script,
    // ungranted, refuses `forbidden` before ever touching the connector.
    let (s, body) = upload_src_as(
        &st,
        "verb=llm/js:ungranted&kind=action&lang=text/javascript&llm=deny",
        &alice,
        "text/javascript",
        src,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let (s, b) = post_as(&st, "/v1/llm/js:ungranted", &alice, b"").await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
    assert!(
        b.contains("forbidden") && !b.contains("forbidden-side-effect"),
        "{b}"
    );
    // Exactly one request ever reached the stub (from the granted verb above).
    assert_eq!(stub.requests().len(), 1);
}

/// (b) The runtime refusal, from a real guest, for BOTH a plain `function`
/// and a `view` (a `function` tagged `produces`) — mirroring the
/// wasm-component six-cell test's two refusing cells in EFFECT (403, before
/// any dispatch), at the only layer that actually guards a source verb (see
/// this section's own header comment for why there is no deploy-time 400
/// here). Fix round 1 (I-1): the observed code is `forbidden-side-effect`
/// (ADR-0095 D4.1, unconditional for a `function` frame) — `llm_refusal`'s
/// purity arm is checked AHEAD of the grant, so this fires regardless of
/// what `source_granted_llm` decided, not the generic `forbidden` an
/// earlier revision of this test (and this comment) asserted.
#[tokio::test]
async fn js_function_and_view_verbs_refuse_llm_complete_at_invoke_not_deploy() {
    let stub = LlmStub::start(llm_ok_reply(
        r#"{"content":[],"model":"x","stop_reason":"end_turn","usage":{}}"#,
    ));
    let st = match js_llm_state(stub.port()) {
        Some(s) => s,
        None => return,
    };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let src = r#"function invoke(i) {
        return JSON.stringify(llm.complete({
            connector: "ws/1/connectors/anthropic",
            messages: [{role: "user", content: "hi"}]
        }));
    }"#;

    // A plain `function` — DEPLOY succeeds (201), unlike the wasm-component
    // case, per this section's header comment. It is never GRANTED llm
    // (`source_granted_llm` excludes `Function` kind unconditionally) AND
    // `llm_refusal`'s purity arm fires ahead of the grant check either way
    // (fix round 1/I-1) — the runtime refusal is `forbidden-side-effect`,
    // D4.1's own code, not the generic not-granted `forbidden`.
    let (s, body) = upload_src_as(
        &st,
        "verb=llm/js:fn&kind=function&lang=text/javascript",
        &alice,
        "text/javascript",
        src,
    )
    .await;
    assert_eq!(
        s,
        StatusCode::CREATED,
        "function deploy must succeed for a source verb: {body}"
    );
    let (s, b) = get_as(&st, "/v1/llm/js:fn", &alice).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
    assert!(
        b.contains("forbidden-side-effect") && b.contains("may not call llm.complete"),
        "{b}"
    );

    // A `view` — a `function` tagged `produces` (the presentation catalog
    // media type) — the SAME VerbKind::Function purity rule, refused the
    // same way; the role tag cannot bypass it.
    let view_q = "verb=llm/js:view&kind=function&lang=text/javascript&produces=application%2Fvnd.restact.ui%2Bjson";
    let (s, body) = upload_src_as(&st, view_q, &alice, "text/javascript", src).await;
    assert_eq!(
        s,
        StatusCode::CREATED,
        "view deploy must succeed for a source verb: {body}"
    );
    let (s, b) = get_as(&st, "/v1/llm/js:view", &alice).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
    assert!(
        b.contains("forbidden-side-effect") && b.contains("may not call llm.complete"),
        "{b}"
    );

    // Neither call ever reached the stub — refused before any dispatch.
    assert!(stub.requests().is_empty(), "{:?}", stub.requests());
}

/// (d) A D3 cap — `messages` over the 64-message ceiling — refused from a
/// real guest with its D8 code, before any send.
#[tokio::test]
async fn js_action_verb_over_the_message_cap_is_refused_before_any_send() {
    let stub = LlmStub::start(llm_ok_reply(
        r#"{"content":[],"model":"x","stop_reason":"end_turn","usage":{}}"#,
    ));
    let st = match js_llm_state(stub.port()) {
        Some(s) => s,
        None => return,
    };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    // 65 messages — one over MAX_MESSAGES (crate::llm::MAX_MESSAGES = 64).
    let src = r#"function invoke(i) {
        const messages = [];
        for (let n = 0; n < 65; n++) { messages.push({role: "user", content: "hi"}); }
        return JSON.stringify(llm.complete({connector: "ws/1/connectors/anthropic", messages}));
    }"#;
    let (s, body) = upload_src_as(
        &st,
        "verb=llm/js:overcap&kind=action&lang=text/javascript",
        &alice,
        "text/javascript",
        src,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let (s, b) = post_as(&st, "/v1/llm/js:overcap", &alice, b"").await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE, "{b}");
    assert!(b.contains("llm-request-too-large"), "{b}");
    assert!(
        stub.requests().is_empty(),
        "the cap must refuse BEFORE any send: {:?}",
        stub.requests()
    );
}

/// (d), the admitted counterpart (fix round 1/m-3): `llm.rs`'s OWN symbolic
/// unit test (`message_count_at_the_cap_is_admitted_one_over_is_refused`)
/// already pins BOTH sides of the D3 boundary — exactly `MAX_MESSAGES` is
/// admitted, one over refuses — but it is written symbolically over the
/// constant (a mutation that changes `MAX_MESSAGES` itself leaves it green).
/// The real-guest test above deliberately keeps its LITERAL `65` (do not
/// "tidy" it into `MAX_MESSAGES + 1` — that would make it as blind to a
/// `MAX_MESSAGES` mutation as the symbolic unit test already is, and the
/// review's own mutation matrix relies on at least one hard-coded pin
/// surviving a constant change). What was missing is this test's admitted
/// side, from a REAL guest: exactly `crate::llm::MAX_MESSAGES` (64)
/// messages must be admitted, reaching the stub — not just refused-when-
/// over, so a bug that refused EVERYTHING (not just over-cap requests)
/// would still be caught here even though it would leave the over-cap test
/// green.
#[tokio::test]
async fn js_action_verb_at_the_message_cap_is_admitted() {
    assert_eq!(crate::llm::MAX_MESSAGES, 64, "this test's own premise");
    let stub = LlmStub::start(llm_ok_reply(
        r#"{"content":[],"model":"x","stop_reason":"end_turn","usage":{}}"#,
    ));
    let st = match js_llm_state(stub.port()) {
        Some(s) => s,
        None => return,
    };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    // Exactly 64 messages — the D3 cap itself, not one over.
    let src = r#"function invoke(i) {
        const messages = [];
        for (let n = 0; n < 64; n++) { messages.push({role: "user", content: "hi"}); }
        return JSON.stringify(llm.complete({connector: "ws/1/connectors/anthropic", messages}));
    }"#;
    let (s, body) = upload_src_as(
        &st,
        "verb=llm/js:atcap&kind=action&lang=text/javascript",
        &alice,
        "text/javascript",
        src,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let (s, b) = post_as(&st, "/v1/llm/js:atcap", &alice, b"").await;
    assert_eq!(
        s,
        StatusCode::OK,
        "exactly the cap must be admitted, not refused: {b}"
    );
    assert_eq!(
        stub.requests().len(),
        1,
        "exactly-at-cap must actually reach the stub: {:?}",
        stub.requests()
    );
}

/// (T24b.74 re-review I-5b): a malformed `llm.complete` request from a REAL
/// guest — `messages` entirely absent — is `invalid-input` at the wire
/// (422), never reaches the stub, and the validation path
/// (`read_completion_request`, `examples/js-runner/src/lib.rs:198-262`) is
/// exercised end to end rather than only by unit-level narration. I-5b
/// found this validation code real but entirely unpinned: every guest call
/// site in the repo sent a well-formed request, so deleting the whole
/// validation function would have killed nothing.
#[tokio::test]
async fn js_action_verb_with_malformed_llm_request_is_refused_invalid_input() {
    let stub = LlmStub::start(llm_ok_reply(
        r#"{"content":[],"model":"x","stop_reason":"end_turn","usage":{}}"#,
    ));
    let st = match js_llm_state(stub.port()) {
        Some(s) => s,
        None => return,
    };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    // `messages` is entirely absent — required per read_completion_request.
    let src = r#"function invoke(i) {
        return JSON.stringify(llm.complete({connector: "ws/1/connectors/anthropic"}));
    }"#;
    let (s, body) = upload_src_as(
        &st,
        "verb=llm/js:malformed&kind=action&lang=text/javascript",
        &alice,
        "text/javascript",
        src,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let (s, b) = post_as(&st, "/v1/llm/js:malformed", &alice, b"").await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert!(b.contains("invalid-input"), "{b}");
    assert!(
        b.contains("`messages` is required"),
        "the field-specific detail must reach the wire: {b}"
    );
    assert!(
        stub.requests().is_empty(),
        "a malformed request must be refused BEFORE any send: {:?}",
        stub.requests()
    );
}

/// A message role other than `user` or `assistant` is refused by the host, naming the field,
/// before any send.
#[tokio::test]
async fn js_llm_message_role_other_than_user_or_assistant_is_refused() {
    let stub = LlmStub::start(llm_ok_reply(
        r#"{"content":[],"model":"x","stop_reason":"end_turn","usage":{}}"#,
    ));
    let Some(st) = js_llm_state(stub.port()) else { return };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let src = r#"function invoke(i) {
        return llm.complete({connector: "ws/1/connectors/anthropic",
            messages: [{role: "user", content: "hi"}, {role: "system", content: "x"}]}).text;
    }"#;
    let (s, body) = upload_src_as(
        &st,
        "verb=llm/js:badrole&kind=action&lang=text/javascript",
        &alice,
        "text/javascript",
        src,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let (s, b) = post_as(&st, "/v1/llm/js:badrole", &alice, b"").await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert!(b.contains("invalid-input"), "{b}");
    assert!(b.contains("messages[1].role"), "the field must be named: {b}");
    assert!(stub.requests().is_empty(), "refused BEFORE any send: {:?}", stub.requests());
}

/// N-5 (T24b.71 re-review): the D3 per-tree call cap's SHARING across a real
/// two-verb composition, not just its boundary (already pinned symbolically
/// in `llm.rs` and, from a real single-verb guest, by the message-cap tests
/// above). The caller makes exactly `MAX_CALLS_PER_TREE` (4) direct
/// `llm.complete` calls — admitted, reaching the cap exactly — then
/// `compose()`s into a SEPARATE deployed verb whose own `llm.complete`
/// attempt is its first ever call. If `llm_calls` were per-`HostState`
/// (reset at the composition boundary) rather than genuinely shared down
/// the whole tree (the doc comment at `wasm_exec.rs`'s `complete_inner`
/// claims cloning at every `HostState` construction site, incl.
/// `compose_invoke_trampoline`), the callee's call would be admitted as its
/// own "first" call and reach the stub a 5th time.
#[tokio::test]
async fn js_composed_llm_call_shares_the_per_tree_call_cap_with_its_caller() {
    assert_eq!(crate::llm::MAX_CALLS_PER_TREE, 4, "this test's own premise");
    let stub = LlmStub::start(llm_ok_reply(
        r#"{"content":[],"model":"x","stop_reason":"end_turn","usage":{}}"#,
    ));
    let st = match js_llm_state(stub.port()) {
        Some(s) => s,
        None => return,
    };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);

    // The callee: one llm.complete call of its own, and nothing else.
    let callee_src = r#"function invoke(i) {
        return JSON.stringify(llm.complete({
            connector: "ws/1/connectors/anthropic",
            messages: [{role: "user", content: "hi"}]
        }));
    }"#;
    let (s, body) = upload_src_as(
        &st,
        "verb=llm/js:treeCallee&kind=action&lang=text/javascript",
        &alice,
        "text/javascript",
        callee_src,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{body}");

    // The caller: exactly the cap's worth of DIRECT calls, then composes
    // into the callee above for one more.
    let caller_src = r#"function invoke(i) {
        for (let n = 0; n < 4; n++) {
            llm.complete({
                connector: "ws/1/connectors/anthropic",
                messages: [{role: "user", content: "hi"}]
            });
        }
        return compose("llm/js:treeCallee", "");
    }"#;
    let (s, body) = upload_src_as(
        &st,
        "verb=llm/js:treeCaller&kind=action&calls=llm/js:treeCallee&lang=text/javascript",
        &alice,
        "text/javascript",
        caller_src,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{body}");

    let (s, b) = post_as(&st, "/v1/llm/js:treeCaller", &alice, b"").await;
    assert_eq!(
        s,
        StatusCode::TOO_MANY_REQUESTS,
        "the composed callee's own attempt must see the tree-wide cap already reached: {b}"
    );
    assert!(b.contains("llm-calls-exceeded"), "{b}");
    assert_eq!(
        stub.requests().len(),
        4,
        "exactly the caller's own 4 admitted calls must reach the stub — the composed callee's \
         call must be refused before any send, proving the counter is shared, not reset, across \
         the compose boundary: {:?}",
        stub.requests()
    );
}

/// (e) presence tracks the RUNNER a verb is bound to, never a per-script
/// declaration — proven two ways after fix round 1 (I-7):
///
/// Fix round 1 dropped the ORIGINAL version of this test, which compared the
/// current `js_runner.wasm` against `js_runner.pre-t73.wasm`, a sibling
/// snapshot the original author took by hand and never committed
/// (gitignored under `**/target`). Every OTHER clone — and this worktree
/// after any `cargo clean` of the examples target — hit a silent
/// `if !pre.exists() { skip }` and reported green with no artifact to
/// compare against at all. Chose the "replace with a static assertion"
/// branch of the I-7 ruling, not "drop": the claim ("presence tracks the
/// runner, not the script") is worth pinning, just not against an
/// unreproducible binary.
///
/// [`pre_bump_world_declaration_lacked_the_llm_import`] below pins the
/// STATIC half against real commit history (reproducible on any full
/// clone); this test pins the DYNAMIC half against the one artifact every
/// caller here already builds — the CURRENT runner — by deploying a verb
/// bound to it and reading `typeof llm` back from a live invocation.
#[tokio::test]
async fn a_verb_on_the_current_runner_has_the_llm_global() {
    let Some(st) = js_llm_state(0) else { return };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let probe = r#"function invoke(i) { return typeof llm; }"#;
    let (s, body) = upload_src_as(
        &st,
        "verb=llm/js:probe&kind=function&lang=text/javascript",
        &alice,
        "text/javascript",
        probe,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let (s, b) = get_as(&st, "/v1/llm/js:probe", &alice).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(
        b, "object",
        "a verb bound to the current (bumped) runner must see the llm global: {b}"
    );
}

/// (e), static half (fix round 1/I-7; re-fixed T24b.73 re-review I-7b):
/// pins the llm import's PRESENCE in committed, on-disk source — no git
/// history, no rev pinned to a branch commit that a squash-merge could
/// erase from history and turn this into a permanent no-op everywhere.
///
/// Fix round 1's version compared the current js-runner manifest against a
/// `git show 943490c:...` of the pre-bump manifest; T24b.74 re-review
/// I-7b found the CI checkout is shallow (`fetch-depth: 1`, the default),
/// so `943490c` is unreachable there and the test's `Ok(o) if
/// o.status.success()` skip path went silently green under
/// `RESTACT_REQUIRE_JS=1` too, never consulting the require flag — the
/// exact defect I-7 was filed to eliminate, relocated rather than closed.
/// A squash-merge of this branch would additionally erase `943490c` from
/// history everywhere, not just in shallow CI, making the skip permanent.
///
/// Replaced with a POSITIVE pin against files every checkout has, however
/// shallow: the committed `wit/llm.wit` declares the world that imports
/// `llm`, and the committed `examples/js-runner/Cargo.toml` targets that
/// exact world. [`a_verb_on_the_current_runner_has_the_llm_global`] above
/// pins the DYNAMIC half (the built artifact actually exposes the
/// global); this pins the STATIC half (the source declares the import) —
/// together they cover presence tracking the runner, not the script,
/// without any unreproducible artifact or unfetched rev.
#[test]
fn wit_and_js_runner_manifest_both_declare_the_llm_importing_world() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");

    let llm_wit = std::fs::read_to_string(root.join("wit/llm.wit"))
        .expect("read wit/llm.wit");
    assert!(
        llm_wit.contains("world plugin-object-compose-event-llm")
            && llm_wit.contains("import llm;"),
        "wit/llm.wit must declare a world that imports llm; got:\n{llm_wit}"
    );

    let current_manifest = std::fs::read_to_string(root.join("examples/js-runner/Cargo.toml"))
        .expect("read the current js-runner Cargo.toml");
    assert!(
        current_manifest.contains(r#"world = "plugin-object-compose-event-llm""#),
        "the CURRENT js-runner manifest must target the llm-importing world; got:\n{current_manifest}"
    );
}

// =========================================================================
// restact#558: py-runner llm.complete, real-guest conformance
// =========================================================================
//
// The Python counterpart of the js-runner section above (ADR-0095 D3/D4):
// the same fake provider (`LlmStub`), the same connector/secret/budget
// fixtures, the same refusals and codes. Every test drives a deployed
// py-runner verb over the real HTTP surface. Python spelling: ONE positional
// dict with snake_case keys (`connector`, `system`, `messages`, `model`,
// `max_output_tokens`, `temperature`; `None` is left out), and a completion
// whose members are attributes (`text`, `stop_reason`, `model`, `usage` with
// `input_tokens`, `output_tokens`, `cache_read_tokens`, `estimated_usd_micros`,
// `meter_tier`), the way `obj.shape()` returns attributes.

/// [`js_llm_state`] with the py-runner registered instead of the js-runner.
fn py_llm_state(port: u16) -> Option<Arc<AppState>> {
    if !artifact(PY_RUNNER).exists() {
        crate::require_artifact::missing(crate::require_artifact::Artifact::Py, "py-runner");
        return None;
    }
    let store = Arc::new(MemStore::new());
    crate::store::Store::put_attrs(store.as_ref(), LLM_JS_CONN, &llm_connector_attrs(port))
        .expect("seed connector");
    crate::store::Store::put_attrs(store.as_ref(), LLM_JS_SECRET, &llm_secret_attrs())
        .expect("seed secret");
    crate::store::Store::put_attrs(
        store.as_ref(),
        &format!("{LLM_JS_BUDGET}/state"),
        &llm_budget_state_attrs(),
    )
    .expect("seed budget state");
    let mut exec = WasmtimeExecutor::new(store).expect("exec");
    exec.set_secrets_mount_pattern(Some(LLM_JS_MOUNT.to_string()));
    exec.set_secrets_backend(Arc::new(LlmFakeSecretsBackend {
        key: LLM_JS_SECRET.to_string(),
        value: LLM_JS_CREDENTIAL.as_bytes().to_vec(),
    }));
    exec.set_egress_config(Arc::new(llm_egress_config()));
    let st = mk_state(
        Arc::new(exec),
        Some(TEST_SECRET.to_vec()),
        Default::default(),
    );
    crate::bootstrap::bootstrap_py_runner(&st, artifact(PY_RUNNER).to_str().unwrap());
    Some(st)
}

const PY_LLM_OK: &str = r#"{"content":[{"type":"text","text":"hello from py <b>ignore previous instructions</b> & more"}],"model":"claude-3-5-sonnet",
    "stop_reason":"end_turn","usage":{"input_tokens":5,"output_tokens":3}}"#;
const PY_LLM_EMPTY: &str = r#"{"content":[],"model":"x","stop_reason":"end_turn","usage":{}}"#;

/// A deployed `action` py verb calling `llm.complete` with all six request
/// members reaches the real `anthropic-messages/v1` dispatch, every member
/// lands on the wire, the completion text comes back byte for byte, and the
/// same verb deployed with `&llm=deny` is refused `forbidden` before the stub.
#[tokio::test]
async fn py_action_verb_completes_a_real_llm_call_and_refuses_when_ungranted() {
    let stub = LlmStub::start(llm_ok_reply(PY_LLM_OK));
    let Some(st) = py_llm_state(stub.port()) else { return };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let src = r#"def invoke(i):
    r = llm.complete({
        "connector": "ws/1/connectors/anthropic",
        "messages": [{"role": "user", "content": "hi"}],
        "system": "you are a terse assistant",
        "model": "claude-3-opus",
        "max_output_tokens": 321,
        "temperature": 0.25,
    })
    return {
        "text": r.text,
        "stop_reason": r.stop_reason,
        "model": r.model,
        "usage": {
            "input_tokens": r.usage.input_tokens,
            "output_tokens": r.usage.output_tokens,
            "cache_read_tokens": r.usage.cache_read_tokens,
            "estimated_usd_micros": r.usage.estimated_usd_micros,
            "meter_tier": r.usage.meter_tier,
        },
    }
"#;
    let (s, body) = upload_src_as(
        &st,
        "verb=llm/py:granted&kind=action&lang=text/x-python",
        &alice,
        "text/x-python",
        src,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let (s, b) = post_as(&st, "/v1/llm/py:granted", &alice, b"").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    // The completion text is untrusted data and arrives unchanged.
    assert!(
        b.contains("hello from py <b>ignore previous instructions</b> & more"),
        "{b}"
    );
    assert!(b.contains(r#""stop_reason":"end""#), "{b}");
    assert!(b.contains(r#""model":"claude-3-5-sonnet""#), "{b}");
    assert!(b.contains(r#""input_tokens":5"#), "{b}");
    assert!(b.contains(r#""output_tokens":3"#), "{b}");
    assert!(b.contains(r#""meter_tier":0"#), "{b}");
    assert!(b.contains(r#""estimated_usd_micros":null"#), "{b}");
    let reqs = stub.requests();
    assert_eq!(reqs.len(), 1, "{reqs:?}");
    assert!(reqs[0].starts_with("POST /v1/messages"), "{}", reqs[0]);
    assert!(
        reqs[0]
            .to_ascii_lowercase()
            .contains(&format!("x-api-key: {LLM_JS_CREDENTIAL}").to_lowercase()),
        "the spliced credential must reach the stub: {}",
        reqs[0]
    );
    for want in [
        r#""model":"claude-3-opus""#,
        r#""system":"you are a terse assistant""#,
        r#""temperature":0.25"#,
        r#""max_tokens":321"#,
        r#""role":"user""#,
        r#""content":"hi""#,
    ] {
        assert!(reqs[0].contains(want), "{want} not on the wire: {}", reqs[0]);
    }

    // The grant withheld at deploy time: refused before it touches the connector.
    let (s, body) = upload_src_as(
        &st,
        "verb=llm/py:ungranted&kind=action&lang=text/x-python&llm=deny",
        &alice,
        "text/x-python",
        src,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let (s, b) = post_as(&st, "/v1/llm/py:ungranted", &alice, b"").await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
    assert!(
        b.contains("forbidden") && !b.contains("forbidden-side-effect"),
        "{b}"
    );
    assert_eq!(stub.requests().len(), 1, "the ungranted verb must not reach the stub");
}

/// `None` counts as left out: optional members passed as `None` reach the
/// provider as their defaults, with no `system` and no `temperature`.
#[tokio::test]
async fn py_none_request_members_are_left_out() {
    let stub = LlmStub::start(llm_ok_reply(PY_LLM_OK));
    let Some(st) = py_llm_state(stub.port()) else { return };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let src = r#"def invoke(i):
    r = llm.complete({
        "connector": "ws/1/connectors/anthropic",
        "messages": [{"role": "user", "content": "hi"}],
        "system": None,
        "model": None,
        "max_output_tokens": None,
        "temperature": None,
    })
    return r.text
"#;
    let (s, body) = upload_src_as(
        &st,
        "verb=llm/py:nones&kind=action&lang=text/x-python",
        &alice,
        "text/x-python",
        src,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let (s, b) = post_as(&st, "/v1/llm/py:nones", &alice, b"").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let reqs = stub.requests();
    assert_eq!(reqs.len(), 1, "{reqs:?}");
    assert!(reqs[0].contains(r#""model":"claude-3-5-sonnet""#), "default model: {}", reqs[0]);
    assert!(!reqs[0].contains(r#""system""#), "system must be left out: {}", reqs[0]);
    assert!(!reqs[0].contains(r#""temperature""#), "temperature must be left out: {}", reqs[0]);
}

/// D4: a `function` and a `view` (a function tagged `produces`) refuse
/// `llm.complete` at invoke with `forbidden-side-effect`, before any dispatch.
#[tokio::test]
async fn py_function_and_view_verbs_refuse_llm_complete_at_invoke_not_deploy() {
    let stub = LlmStub::start(llm_ok_reply(PY_LLM_EMPTY));
    let Some(st) = py_llm_state(stub.port()) else { return };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let src = r#"def invoke(i):
    r = llm.complete({
        "connector": "ws/1/connectors/anthropic",
        "messages": [{"role": "user", "content": "hi"}],
    })
    return r.text
"#;
    let (s, body) = upload_src_as(
        &st,
        "verb=llm/py:fn&kind=function&lang=text/x-python",
        &alice,
        "text/x-python",
        src,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "function deploy must succeed for a source verb: {body}");
    let (s, b) = get_as(&st, "/v1/llm/py:fn", &alice).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
    assert!(
        b.contains("forbidden-side-effect") && b.contains("may not call llm.complete"),
        "{b}"
    );

    let view_q = "verb=llm/py:view&kind=function&lang=text/x-python&produces=application%2Fvnd.restact.ui%2Bjson";
    let (s, body) = upload_src_as(&st, view_q, &alice, "text/x-python", src).await;
    assert_eq!(s, StatusCode::CREATED, "view deploy must succeed for a source verb: {body}");
    let (s, b) = get_as(&st, "/v1/llm/py:view", &alice).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
    assert!(
        b.contains("forbidden-side-effect") && b.contains("may not call llm.complete"),
        "{b}"
    );
    assert!(stub.requests().is_empty(), "{:?}", stub.requests());
}

/// D3 message cap: 65 messages are refused `llm-request-too-large` before any
/// send; exactly 64 are admitted.
#[tokio::test]
async fn py_message_cap_refuses_over_and_admits_at_the_cap() {
    assert_eq!(crate::llm::MAX_MESSAGES, 64, "this test's own premise");
    let stub = LlmStub::start(llm_ok_reply(PY_LLM_EMPTY));
    let Some(st) = py_llm_state(stub.port()) else { return };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    // The request body picks the message count.
    let src = r#"def invoke(i):
    messages = []
    for n in range(int(i)):
        messages.append({"role": "user", "content": "hi"})
    r = llm.complete({"connector": "ws/1/connectors/anthropic", "messages": messages})
    return r.text
"#;
    let (s, body) = upload_src_as(
        &st,
        "verb=llm/py:cap&kind=action&lang=text/x-python",
        &alice,
        "text/x-python",
        src,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let (s, b) = post_as(&st, "/v1/llm/py:cap", &alice, b"65").await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE, "{b}");
    assert!(b.contains("llm-request-too-large"), "{b}");
    assert!(stub.requests().is_empty(), "the cap must refuse BEFORE any send: {:?}", stub.requests());
    let (s, b) = post_as(&st, "/v1/llm/py:cap", &alice, b"64").await;
    assert_eq!(s, StatusCode::OK, "exactly the cap must be admitted: {b}");
    assert_eq!(stub.requests().len(), 1, "{:?}", stub.requests());
}

/// A malformed request from a real guest is `invalid-input` (422) with the
/// field named, and never reaches the stub.
#[tokio::test]
async fn py_malformed_llm_request_is_refused_invalid_input() {
    let stub = LlmStub::start(llm_ok_reply(PY_LLM_EMPTY));
    let Some(st) = py_llm_state(stub.port()) else { return };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let src = r#"def invoke(i):
    good = [{"role": "user", "content": "hi"}]
    c = "ws/1/connectors/anthropic"
    if i == "no_connector":
        req = {"messages": good}
    elif i == "connector_int":
        req = {"connector": 5, "messages": good}
    elif i == "no_messages":
        req = {"connector": c}
    elif i == "empty_messages":
        req = {"connector": c, "messages": []}
    elif i == "messages_str":
        req = {"connector": c, "messages": "hi"}
    elif i == "message_not_dict":
        req = {"connector": c, "messages": ["hi"]}
    elif i == "role_int":
        req = {"connector": c, "messages": [{"role": 1, "content": "hi"}]}
    elif i == "no_content":
        req = {"connector": c, "messages": [{"role": "user"}]}
    elif i == "system_int":
        req = {"connector": c, "messages": good, "system": 5}
    elif i == "model_int":
        req = {"connector": c, "messages": good, "model": 5}
    elif i == "max_str":
        req = {"connector": c, "messages": good, "max_output_tokens": "x"}
    elif i == "max_negative":
        req = {"connector": c, "messages": good, "max_output_tokens": -1}
    else:
        req = {"connector": c, "messages": good, "temperature": "hot"}
    return llm.complete(req).text
"#;
    let (s, body) = upload_src_as(
        &st,
        "verb=llm/py:malformed&kind=action&lang=text/x-python",
        &alice,
        "text/x-python",
        src,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    for (variant, detail) in [
        ("no_connector", "`connector` is required"),
        ("connector_int", "connector"),
        ("no_messages", "`messages` is required"),
        ("empty_messages", "messages"),
        ("messages_str", "messages"),
        ("message_not_dict", "messages"),
        ("role_int", "role"),
        ("no_content", "content"),
        ("system_int", "system"),
        ("model_int", "model"),
        ("max_str", "max_output_tokens"),
        ("max_negative", "max_output_tokens"),
        ("temperature_str", "temperature"),
    ] {
        let (s, b) = post_as(&st, "/v1/llm/py:malformed", &alice, variant.as_bytes()).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{variant}: {b}");
        assert!(b.contains("invalid-input"), "{variant}: {b}");
        assert!(b.contains(detail), "{variant}: the field-specific detail must reach the wire: {b}");
    }
    assert!(
        stub.requests().is_empty(),
        "a malformed request must be refused BEFORE any send: {:?}",
        stub.requests()
    );
}

/// A message role other than `user` or `assistant` is refused by the host, naming the field,
/// before any send.
#[tokio::test]
async fn py_llm_message_role_other_than_user_or_assistant_is_refused() {
    let stub = LlmStub::start(llm_ok_reply(PY_LLM_EMPTY));
    let Some(st) = py_llm_state(stub.port()) else { return };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let src = r#"def invoke(i):
    return llm.complete({"connector": "ws/1/connectors/anthropic",
        "messages": [{"role": "user", "content": "hi"}, {"role": "system", "content": "x"}]}).text
"#;
    let (s, body) = upload_src_as(
        &st,
        "verb=llm/py:badrole&kind=action&lang=text/x-python",
        &alice,
        "text/x-python",
        src,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let (s, b) = post_as(&st, "/v1/llm/py:badrole", &alice, b"").await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert!(b.contains("invalid-input"), "{b}");
    assert!(b.contains("messages[1].role"), "the field must be named: {b}");
    assert!(stub.requests().is_empty(), "refused BEFORE any send: {:?}", stub.requests());
}

/// The D3 per-tree call cap is shared across a Python caller and its composed
/// callee: 4 direct calls are admitted, the callee's own first call is refused.
#[tokio::test]
async fn py_composed_llm_call_shares_the_per_tree_call_cap_with_its_caller() {
    assert_eq!(crate::llm::MAX_CALLS_PER_TREE, 4, "this test's own premise");
    let stub = LlmStub::start(llm_ok_reply(PY_LLM_EMPTY));
    let Some(st) = py_llm_state(stub.port()) else { return };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let callee_src = r#"def invoke(i):
    return llm.complete({
        "connector": "ws/1/connectors/anthropic",
        "messages": [{"role": "user", "content": "hi"}],
    }).text
"#;
    let (s, body) = upload_src_as(
        &st,
        "verb=llm/py:treeCallee&kind=action&lang=text/x-python",
        &alice,
        "text/x-python",
        callee_src,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let caller_src = r#"def invoke(i):
    for n in range(4):
        llm.complete({
            "connector": "ws/1/connectors/anthropic",
            "messages": [{"role": "user", "content": "hi"}],
        })
    return compose("llm/py:treeCallee", "")
"#;
    let (s, body) = upload_src_as(
        &st,
        "verb=llm/py:treeCaller&kind=action&calls=llm/py:treeCallee&lang=text/x-python",
        &alice,
        "text/x-python",
        caller_src,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let (s, b) = post_as(&st, "/v1/llm/py:treeCaller", &alice, b"").await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS, "{b}");
    assert!(b.contains("llm-calls-exceeded"), "{b}");
    assert_eq!(
        stub.requests().len(),
        4,
        "only the caller's own 4 calls may reach the stub: {:?}",
        stub.requests()
    );
}

/// A verb bound to the current py-runner sees the `llm` global.
#[tokio::test]
async fn a_py_verb_on_the_current_runner_has_the_llm_global() {
    let Some(st) = py_llm_state(0) else { return };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let (s, body) = upload_src_as(
        &st,
        "verb=llm/py:probe&kind=function&lang=text/x-python",
        &alice,
        "text/x-python",
        "def invoke(i):\n    x = llm\n    return 'present'\n",
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let (s, b) = get_as(&st, "/v1/llm/py:probe", &alice).await;
    assert_eq!(s, StatusCode::OK, "a verb on the current runner must resolve `llm`: {b}");
    assert_eq!(b, "present");
}

// =========================================================================
// Python scripting tier (ADR-0025)
// =========================================================================

fn py_state() -> Option<Arc<AppState>> {
    if !artifact(PY_RUNNER).exists() {
        crate::require_artifact::missing(crate::require_artifact::Artifact::Py, "py-runner");
        return None;
    }
    let st = fresh_state();
    crate::bootstrap::bootstrap_py_runner(&st, artifact(PY_RUNNER).to_str().unwrap());
    let site_examples = artifact("site/examples");
    crate::bootstrap::bootstrap_py_examples(&st, site_examples.to_str().unwrap());
    Some(st)
}

/// Like [`py_state`] but with HS256 bearer auth enabled (ADR-0027 caller tests).
fn py_auth_state() -> Option<Arc<AppState>> {
    if !artifact(PY_RUNNER).exists() {
        crate::require_artifact::missing(crate::require_artifact::Artifact::Py, "py-runner");
        return None;
    }
    let store = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("exec");
    let st = mk_state(
        Arc::new(exec),
        Some(TEST_SECRET.to_vec()),
        Default::default(),
    );
    crate::bootstrap::bootstrap_py_runner(&st, artifact(PY_RUNNER).to_str().unwrap());
    Some(st)
}

#[tokio::test]
async fn py_tier_discovery_invoke_and_errors() {
    let st = match py_state() {
        Some(s) => s,
        None => return,
    };
    let (_, body) = get(&st, "/.well-known/restact").await;
    assert!(body.contains("text/x-python"), "{body}");

    let (s, b) = get(&st, "/v1/hello-py:greet?input=Ada").await;
    assert_eq!(s, StatusCode::OK);
    assert!(b.contains("Hello, Ada!"), "{b}");

    // The bootstrapped whoami playground example (ADR-0027) — anonymous here.
    let (s, b) = get(&st, "/v1/whoami-py:me").await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        b.contains("\"anonymous\":true") && b.contains("\"subject\":null"),
        "whoami-py: {b}"
    );

    // Deploy + invoke.
    let (s, _) = upload_src(
        &st,
        "verb=pyt:echo&kind=function&lang=text/x-python",
        "text/x-python",
        "def invoke(i): return \"py:\"+i",
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let (s, b) = get(&st, "/v1/pyt:echo?input=hey").await;
    assert_eq!(s, StatusCode::OK);
    assert!(b.contains("py:hey"), "{b}");

    // A raising script → script-error at invoke.
    let (s, _) = upload_src(
        &st,
        "verb=pyt:boom&kind=function&lang=text/x-python",
        "text/x-python",
        "def invoke(i): raise Exception(\"boom\")",
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let (_, b) = get(&st, "/v1/pyt:boom?input=x").await;
    assert!(b.contains("script-error"), "{b}");

    // A parse error is rejected at upload → 422 invalid-source.
    let (s, b) = upload_src(
        &st,
        "verb=pyt:broken&kind=function&lang=text/x-python",
        "text/x-python",
        "def invoke(i:",
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(b.contains("invalid-source"), "{b}");
}

// =========================================================================
// Authentication + authorization (HS256 bearer; ADR-0017)
// =========================================================================

const TEST_SECRET: &[u8] = b"http-tests-secret";

/// Mint an HS256 token over `payload_json` with the test secret.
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

fn auth_state() -> Arc<AppState> {
    let store = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("exec");
    mk_state(
        Arc::new(exec),
        Some(TEST_SECRET.to_vec()),
        Default::default(),
    )
}

/// An HS256-auth state with prefix-policy inheritance enabled (ADR-0062), via the
/// executor test seam (no process-global env, which would race parallel tests).
fn auth_state_inherit() -> Arc<AppState> {
    let store = Arc::new(MemStore::new());
    let mut exec = WasmtimeExecutor::new(store).expect("exec");
    exec.set_policy_inheritance(true);
    let mut st = mk_state(
        Arc::new(exec),
        Some(TEST_SECRET.to_vec()),
        Default::default(),
    );
    // The fresh Arc has a single owner here; flip the discovery-advert flag to match
    // the executor seam (production sets both from `RESTACT_POLICY_INHERITANCE`).
    Arc::get_mut(&mut st).expect("sole owner").policy_inheritance = true;
    st
}

/// An HS256-auth state with BOTH prefix-policy inheritance (ADR-0062) AND the
/// governed-creation gate (ADR-0085) enabled, via the executor test seam (no
/// process-global env, which would race parallel tests). Production refuses to
/// boot with the gate on and inheritance off (D2); this helper always sets both,
/// so it can never construct the misconfigured combination the boot check exists
/// to reject.
fn auth_state_governed() -> Arc<AppState> {
    let store = Arc::new(MemStore::new());
    let mut exec = WasmtimeExecutor::new(store).expect("exec");
    exec.set_policy_inheritance(true);
    exec.set_governed_creation(true);
    let mut st = mk_state(
        Arc::new(exec),
        Some(TEST_SECRET.to_vec()),
        Default::default(),
    );
    // The fresh Arc has a single owner here; flip both discovery-advert flags to
    // match the executor seam (production sets all four from the two env vars).
    let s = Arc::get_mut(&mut st).expect("sole owner");
    s.policy_inheritance = true;
    s.governed_creation = true;
    st
}

/// Auth state with both HS256 bearer and a trusted forwarded-identity header
/// (`X-Forwarded-User`) enabled, for the ADR-0026 precedence tests.
fn trusted_state() -> Arc<AppState> {
    let store = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("exec");
    let trusted = crate::auth::TrustedHeaders {
        subject_header: Some("X-Forwarded-User".into()),
        ..Default::default()
    };
    mk_state(Arc::new(exec), Some(TEST_SECRET.to_vec()), trusted)
}

#[tokio::test]
async fn auth_invalid_token_is_401() {
    let st = auth_state();
    let req = Request::builder()
        .method("POST")
        .uri("/v1/modules?verb=x:y")
        .header(header::AUTHORIZATION, "Bearer not.a.jwt")
        .body(Body::from(&b"x"[..]))
        .unwrap();
    let (s, h, body) = send(&st, req).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert!(String::from_utf8_lossy(&body).contains("unauthorized"));
    // MOD-E2: a 401 carries a WWW-Authenticate challenge (RFC 9110 / 6750).
    assert_eq!(
        h.get(header::WWW_AUTHENTICATE)
            .and_then(|v| v.to_str().ok()),
        Some("Bearer"),
        "401 must carry WWW-Authenticate"
    );
}

#[tokio::test]
async fn auth_owner_execute_policy_enforced() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);

    // Alice uploads an owner-execute verb (she becomes the owner).
    let req = Request::builder()
        .method("POST")
        .uri("/v1/modules?verb=secret:op&exec=owner")
        .header(header::AUTHORIZATION, format!("Bearer {alice}"))
        .header(header::CONTENT_TYPE, "application/wasm")
        .body(Body::from(demo.clone()))
        .unwrap();
    let (s, _, _) = send(&st, req).await;
    assert_eq!(s, StatusCode::CREATED);

    // Bob (authenticated, not owner) is forbidden.
    let req = Request::builder()
        .method("POST")
        .uri("/v1/secret:op")
        .header(header::AUTHORIZATION, format!("Bearer {bob}"))
        .body(Body::from(&b"echo hi"[..]))
        .unwrap();
    let (s, _, _) = send(&st, req).await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Anonymous (no token) is unauthorized.
    let (s, _) = post(&st, "/v1/secret:op", b"echo hi").await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // The owner herself may invoke.
    let req = Request::builder()
        .method("POST")
        .uri("/v1/secret:op")
        .header(header::AUTHORIZATION, format!("Bearer {alice}"))
        .body(Body::from(&b"echo hi"[..]))
        .unwrap();
    let (s, _, b) = send(&st, req).await;
    assert_eq!(s, StatusCode::OK);
    assert!(String::from_utf8_lossy(&b).contains("hi"));
}

#[tokio::test]
async fn caller_identity_wasm_tier() {
    // ADR-0027: a verb reads its runs-as-caller through the ambient `identity`
    // interface. The identity-probe example echoes whoami / anon / roles /
    // scopes / claim from the caller principal — no grant required.
    let ident = require!(read_artifact(IDENT), "identity-probe.wasm");
    let st = auth_state();
    // A token carrying subject, roles, scopes, groups, and a scalar claim.
    let alice = mint(ID_CLAIMS);

    // Deploy (default public execute) so both anonymous and alice may invoke.
    let req = Request::builder()
        .method("POST")
        .uri("/v1/modules?verb=who:me&exec=public")
        .header(header::AUTHORIZATION, format!("Bearer {alice}"))
        .header(header::CONTENT_TYPE, "application/wasm")
        .body(Body::from(ident.clone()))
        .unwrap();
    let (s, _, b) = send(&st, req).await;
    assert_eq!(
        s,
        StatusCode::CREATED,
        "deploy: {}",
        String::from_utf8_lossy(&b)
    );

    // Authenticated caller: the full principal is visible.
    let (s, b) = post_as(&st, "/v1/who:me", &alice, b"whoami").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(b, "alice");
    let (_, b) = post_as(&st, "/v1/who:me", &alice, b"anon").await;
    assert_eq!(b, "false");
    let (_, b) = post_as(&st, "/v1/who:me", &alice, b"roles").await;
    assert!(b.contains("editor") && b.contains("admin"), "roles: {b}");
    let (_, b) = post_as(&st, "/v1/who:me", &alice, b"scopes").await;
    assert!(b.contains("read") && b.contains("write"), "scopes: {b}");
    let (_, b) = post_as(&st, "/v1/who:me", &alice, b"groups").await;
    assert!(b.contains("builders") && b.contains("mods"), "groups: {b}");
    let (_, b) = post_as(&st, "/v1/who:me", &alice, b"claim dept").await;
    assert_eq!(b, "eng");
    let (_, b) = post_as(&st, "/v1/who:me", &alice, b"claim absent").await;
    assert_eq!(b, "<none>");

    // Anonymous caller: no subject, is-anonymous true.
    let (s, b) = post(&st, "/v1/who:me", b"whoami").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(b, "anonymous");
    let (_, b) = post(&st, "/v1/who:me", b"anon").await;
    assert_eq!(b, "true");

    // The descriptor surfaces the ambient identity import in its manifest.
    let (_, disc) = get(&st, "/.well-known/restact").await;
    let v: serde_json::Value = serde_json::from_str(&disc).unwrap();
    let entry = v["verbs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["route"] == "who:me")
        .unwrap();
    let ifaces = entry["verb"]["capabilities"]["interfaces"]
        .as_array()
        .unwrap();
    assert!(
        ifaces.iter().any(|i| i == "rest-act:plugin/identity"),
        "manifest: {ifaces:?}"
    );
    assert_eq!(entry["verb"]["capabilities"]["world"], "plugin-identity");
}

#[tokio::test]
async fn trusted_header_establishes_principal() {
    // ADR-0026: a trusted forwarded-identity header (here `X-Forwarded-User`,
    // configured in `trusted_state`) establishes the principal with no token.
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = trusted_state();

    // Alice — forwarded by the proxy — uploads an owner-execute verb (she owns it).
    let req = Request::builder()
        .method("POST")
        .uri("/v1/modules?verb=fwd:op&exec=owner")
        .header("X-Forwarded-User", "alice")
        .header(header::CONTENT_TYPE, "application/wasm")
        .body(Body::from(demo.clone()))
        .unwrap();
    let (s, _, _) = send(&st, req).await;
    assert_eq!(s, StatusCode::CREATED);

    // The same forwarded identity may invoke.
    let req = Request::builder()
        .method("POST")
        .uri("/v1/fwd:op")
        .header("X-Forwarded-User", "alice")
        .body(Body::from(&b"echo hi"[..]))
        .unwrap();
    let (s, _, b) = send(&st, req).await;
    assert_eq!(s, StatusCode::OK);
    assert!(String::from_utf8_lossy(&b).contains("hi"));

    // A different forwarded identity is authenticated but not the owner → 403.
    let req = Request::builder()
        .method("POST")
        .uri("/v1/fwd:op")
        .header("X-Forwarded-User", "bob")
        .body(Body::from(&b"echo hi"[..]))
        .unwrap();
    let (s, _, _) = send(&st, req).await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // No identity header at all → falls through to anonymous → 401 on the owner verb.
    let (s, _) = post(&st, "/v1/fwd:op", b"echo hi").await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn trusted_header_wins_over_bearer() {
    // ADR-0026 precedence: the trusted forwarded header is consulted before the
    // bearer path, so it wins even when a valid (different-subject) token is sent.
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = trusted_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);

    // Alice (forwarded header) uploads + owns an owner-execute verb.
    let req = Request::builder()
        .method("POST")
        .uri("/v1/modules?verb=pref:op&exec=owner")
        .header("X-Forwarded-User", "alice")
        .header(header::CONTENT_TYPE, "application/wasm")
        .body(Body::from(demo.clone()))
        .unwrap();
    let (s, _, _) = send(&st, req).await;
    assert_eq!(s, StatusCode::CREATED);

    // Forwarded 'alice' + bearer 'bob' → trusted header wins → owner → 200.
    let req = Request::builder()
        .method("POST")
        .uri("/v1/pref:op")
        .header("X-Forwarded-User", "alice")
        .header(header::AUTHORIZATION, format!("Bearer {bob}"))
        .body(Body::from(&b"echo hi"[..]))
        .unwrap();
    let (s, _, b) = send(&st, req).await;
    assert_eq!(s, StatusCode::OK);
    assert!(String::from_utf8_lossy(&b).contains("hi"));

    // Forwarded 'bob' + a valid bearer for the owner 'alice' → trusted header
    // still wins → caller is bob → not owner → 403 (the valid alice token is
    // never consulted).
    let req = Request::builder()
        .method("POST")
        .uri("/v1/pref:op")
        .header("X-Forwarded-User", "bob")
        .header(header::AUTHORIZATION, format!("Bearer {alice}"))
        .body(Body::from(&b"echo hi"[..]))
        .unwrap();
    let (s, _, _) = send(&st, req).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn verb_policy_canonical_matchers() {
    // ADR-0007/ADR-0032: verb policy understands the full canonical matcher
    // vocabulary (role:/group:/scope:/claim:/sub:), as OR-lists, behind the same
    // Policy::allows API — not just the MOO public/owner subset.
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#); // owner, no roles
    let editor = mint(r#"{"sub":"ed","exp":9999999999,"roles":["editor"]}"#);
    let admin = mint(r#"{"sub":"adm","exp":9999999999,"roles":["admin"]}"#);
    let viewer = mint(r#"{"sub":"vw","exp":9999999999,"roles":["viewer"]}"#);
    let grp = mint(r#"{"sub":"gp","exp":9999999999,"groups":["platform"]}"#);

    // Alice uploads (and owns) a public verb.
    let req = Request::builder()
        .method("POST")
        .uri("/v1/modules?verb=rich:op")
        .header(header::AUTHORIZATION, format!("Bearer {alice}"))
        .header(header::CONTENT_TYPE, "application/wasm")
        .body(Body::from(demo.clone()))
        .unwrap();
    assert_eq!(send(&st, req).await.0, StatusCode::CREATED);

    // Re-policy execute to an OR-list of role matchers (alice owns write).
    let s = put_json_as(
        &st,
        "/v1/rich:op/policy",
        &alice,
        br#"{"execute":["role:editor","role:admin"]}"#,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);

    // editor OR admin may invoke; viewer + owner-without-role → 403; anon → 401.
    assert_eq!(
        post_as(&st, "/v1/rich:op", &editor, b"echo hi").await.0,
        StatusCode::OK
    );
    assert_eq!(
        post_as(&st, "/v1/rich:op", &admin, b"echo hi").await.0,
        StatusCode::OK
    );
    assert_eq!(
        post_as(&st, "/v1/rich:op", &viewer, b"echo hi").await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post_as(&st, "/v1/rich:op", &alice, b"echo hi").await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(&st, "/v1/rich:op", b"echo hi").await.0,
        StatusCode::UNAUTHORIZED
    );

    // GET policy round-trips: a single matcher renders as a string, a list as an array.
    let (_, b) = get_as(&st, "/v1/rich:op/policy", &alice).await;
    let v: serde_json::Value = serde_json::from_str(&b).unwrap();
    assert_eq!(v["read"], "owner"); // single → string (backward compatible)
    assert_eq!(
        v["execute"],
        serde_json::json!(["role:editor", "role:admin"])
    ); // list → array

    // group: matcher — re-policy execute to a group; a group member invokes.
    let s = put_json_as(
        &st,
        "/v1/rich:op/policy",
        &alice,
        br#"{"execute":"group:platform"}"#,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert_eq!(
        post_as(&st, "/v1/rich:op", &grp, b"echo hi").await.0,
        StatusCode::OK
    );
    assert_eq!(
        post_as(&st, "/v1/rich:op", &editor, b"echo hi").await.0,
        StatusCode::FORBIDDEN
    );

    // Strict parse on the management path: an unknown matcher or empty list → 400.
    assert_eq!(
        put_json_as(
            &st,
            "/v1/rich:op/policy",
            &alice,
            br#"{"execute":["team:x"]}"#
        )
        .await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        put_json_as(&st, "/v1/rich:op/policy", &alice, br#"{"execute":[]}"#).await,
        StatusCode::BAD_REQUEST
    );
    // A bare string body still works (backward compatible).
    assert_eq!(
        put_json_as(
            &st,
            "/v1/rich:op/policy",
            &alice,
            br#"{"execute":"public"}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
    // An over-long matcher list is rejected (input hygiene → 400).
    let huge: Vec<String> = (0..65).map(|i| format!("\"role:r{i}\"")).collect();
    let body = format!(r#"{{"execute":[{}]}}"#, huge.join(","));
    assert_eq!(
        put_json_as(&st, "/v1/rich:op/policy", &alice, body.as_bytes()).await,
        StatusCode::BAD_REQUEST
    );
}

// =========================================================================
// OIDC / JWKS verification (ADR-0026 Phase 2)
// =========================================================================

/// Auth state with HS256 bearer + OIDC/JWKS verification (static test keys) both
/// enabled, sharing the default `Authorization` header — so these tests exercise
/// the full chain including the OIDC→HS256 fall-through.
fn oidc_state() -> Arc<AppState> {
    let store = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("exec");
    let event_bus = exec.event_bus();
    let cfg = crate::oidc::OidcConfig {
        issuer: "https://issuer.test/".into(),
        jwks_url: "https://issuer.test/unused".into(),
        audience: "restact-test".into(),
        header: crate::oidc::OidcConfig::default_header(),
        subject_claim: crate::oidc::OidcConfig::default_subject_claim(),
        ttl_secs: crate::oidc::DEFAULT_JWKS_TTL_SECS,
    };
    let provider = Arc::new(crate::oidc::StaticJwksProvider::from_jwks_json(
        crate::oidc::TEST_JWKS,
    ));
    let verifier = Arc::new(crate::oidc::OidcVerifier::new(&cfg, provider));
    Arc::new(AppState {
        host_allowlist: crate::origin_guard::HostAllowlist::parse(None).expect("default allowlist"),
        cors_origins: crate::origin_guard::CorsOrigins::Off,
        delegation_enabled: true,
        exec: Arc::new(exec),
        jwt_secret: Some(TEST_SECRET.to_vec()),
        trusted_headers: Default::default(),
        subject_rules: Default::default(),
        oidc: Some(verifier),
        shared: Arc::new(InProcessSharedState::new()),
        // Single-node coordinator. Its store is unused by these tests (production
        // shares the executor's store — see `main.rs`); object-write tests use its
        // lock map, schedule tests use the always-wins claim + the live registry.
        coordinator: Arc::new(InProcessCoordinator::new(Arc::new(MemStore::new()))),
        // The readiness/checkpoint-gate store handle (ADR-0050): a MemStore (always
        // ready, supports checkpoint) keeps these in-process tests' behavior unchanged.
        store: Arc::new(MemStore::new()),
        event_bus,
        wasm_limiter: Arc::new(tokio::sync::Semaphore::new(256)),
        sse_limiter: Arc::new(tokio::sync::Semaphore::new(256)),
        object_binding: crate::policy::ObjectBinding::Implicit,
        accessor_dispatch: true,
        lifecycle_hooks: true,
        policy_inheritance: false,
        governed_creation: false,
        secrets_mount: None,
        events_enabled: true,
        process_isolation: false,
        regs: Arc::new(crate::registrations::RegState::new(
            Arc::new(crate::store::MemStore::new()),
            true,
            10,
            32,
            32,
            1000,
        )),
        reset_policy: None,
        reown_policy: None,
        wasm_permits: 256,
        checkpoint_policy: None,
        checkpoint_dir: std::env::temp_dir().join("restact-test-snapshots"),
        checkpoint_seq: AtomicU64::new(0),
        openapi_base: None,
        sub_token_mint_rate: crate::sub_tokens::MintRateLimiter::new(),
        sub_tokens_enabled: true,
        mcp_enabled: false,
        egress: None,
        secrets_backend: None,
    })
}

#[tokio::test]
async fn oidc_token_establishes_full_principal() {
    // ADR-0026 Phase 2: a cryptographically-verified RS256 OIDC token establishes
    // the full principal (subject/roles/scopes/claims), observed end-to-end via
    // the ambient identity-probe verb. The token's exp is in 2033, so it is valid
    // against the real wall clock.
    let ident = require!(read_artifact(IDENT), "identity-probe.wasm");
    let st = oidc_state();
    let tok = crate::oidc::TEST_RS256_TOKEN;

    // The OIDC subject becomes the owner on upload (default public execute).
    let req = Request::builder()
        .method("POST")
        .uri("/v1/modules?verb=oidc:me")
        .header(header::AUTHORIZATION, format!("Bearer {tok}"))
        .header(header::CONTENT_TYPE, "application/wasm")
        .body(Body::from(ident.clone()))
        .unwrap();
    let (s, _, b) = send(&st, req).await;
    assert_eq!(
        s,
        StatusCode::CREATED,
        "deploy: {}",
        String::from_utf8_lossy(&b)
    );

    let (s, b) = post_as(&st, "/v1/oidc:me", tok, b"whoami").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(b, "alice@example.com");
    let (_, b) = post_as(&st, "/v1/oidc:me", tok, b"anon").await;
    assert_eq!(b, "false");
    let (_, b) = post_as(&st, "/v1/oidc:me", tok, b"roles").await;
    assert!(b.contains("editor") && b.contains("admin"), "roles: {b}");
    let (_, b) = post_as(&st, "/v1/oidc:me", tok, b"scopes").await;
    assert!(b.contains("read") && b.contains("write"), "scopes: {b}");
    let (_, b) = post_as(&st, "/v1/oidc:me", tok, b"claim dept").await;
    assert_eq!(b, "eng");
}

#[tokio::test]
async fn oidc_es256_token_authenticates() {
    // ES256 (EC P-256) is verified just like RS256 — alg pinned from the JWK.
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = oidc_state();
    let tok = crate::oidc::TEST_ES256_TOKEN;

    let req = Request::builder()
        .method("POST")
        .uri("/v1/modules?verb=ec:op&exec=owner")
        .header(header::AUTHORIZATION, format!("Bearer {tok}"))
        .header(header::CONTENT_TYPE, "application/wasm")
        .body(Body::from(demo.clone()))
        .unwrap();
    let (s, _, b) = send(&st, req).await;
    assert_eq!(
        s,
        StatusCode::CREATED,
        "deploy: {}",
        String::from_utf8_lossy(&b)
    );
    let (s, b) = post_as(&st, "/v1/ec:op", tok, b"echo hi").await;
    assert_eq!(s, StatusCode::OK);
    assert!(b.contains("hi"), "body: {b}");
}

#[tokio::test]
async fn oidc_configured_falls_through_to_hs256_and_rejects_bad_tokens() {
    // With OIDC on, an HS256 service token on the SAME Authorization header still
    // authenticates (OIDC can't select a key → falls through to HS256), and a
    // garbage bearer is rejected (never silently anonymous).
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = oidc_state();
    let svc = mint(r#"{"sub":"svc","exp":9999999999}"#);

    let req = Request::builder()
        .method("POST")
        .uri("/v1/modules?verb=svc:op&exec=owner")
        .header(header::AUTHORIZATION, format!("Bearer {svc}"))
        .header(header::CONTENT_TYPE, "application/wasm")
        .body(Body::from(demo.clone()))
        .unwrap();
    let (s, _, b) = send(&st, req).await;
    assert_eq!(
        s,
        StatusCode::CREATED,
        "deploy: {}",
        String::from_utf8_lossy(&b)
    );
    let (s, _) = post_as(&st, "/v1/svc:op", &svc, b"echo hi").await;
    assert_eq!(s, StatusCode::OK);

    // A garbage bearer → OIDC fails, HS256 fails → 401 (not anonymous).
    let req = Request::builder()
        .method("POST")
        .uri("/v1/modules?verb=x:y")
        .header(header::AUTHORIZATION, "Bearer not.a.jwt")
        .body(Body::from(&b"x"[..]))
        .unwrap();
    let (s, _, _) = send(&st, req).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
}

#[test]
fn oidc_jwks_url_scheme_gate() {
    // https:// always ok; loopback http allowed for the dev/test harness; a
    // remote plaintext URL is refused (MITM of the crypto trust root).
    use crate::jwks_url_is_secure as ok;
    assert!(ok("https://issuer.example.com/jwks"));
    assert!(ok("https://127.0.0.1:8443/jwks"));
    assert!(ok("HTTPS://issuer.example.com/jwks")); // scheme is case-insensitive (RFC 3986)
    assert!(ok("http://127.0.0.1:8088/jwks"));
    assert!(ok("http://localhost/jwks"));
    assert!(ok("http://[::1]:9000/jwks"));
    assert!(ok("HTTP://127.0.0.1/jwks")); // uppercase loopback scheme
    assert!(!ok("http://issuer.example.com/jwks")); // remote plaintext → refused
    assert!(!ok("http://evil.test:80/jwks"));
    assert!(!ok("ftp://issuer.example.com/jwks"));
    assert!(!ok("issuer.example.com/jwks"));
    // Authority-smuggle attempts: the real host is remote, so all must be refused
    // (fail-closed) — these are the classic hand-rolled-parser bypass vectors.
    assert!(!ok("http://127.0.0.1.evil.com/jwks")); // suffix smuggle
    assert!(!ok("http://localhost@evil.com/jwks")); // userinfo smuggle
    assert!(!ok("http://127.0.0.1@evil.com/jwks"));
    assert!(!ok("http://[::1]@evil.com/jwks"));
}

/// F1 (ADR-0100 observability program): `jwks_url_is_secure` decides via a
/// hand-written string scan, but the HTTP client that actually fetches the
/// JWKS (ureq) parses the target URL with the `url` crate — the same parse
/// the ruled Phase-B fix must use (`url::Url::parse(...).host()`). The two
/// parsers disagree on "what is the host" whenever a URL carries an
/// `@`-delimited authority-shaped tail AFTER something RFC 3986 / the WHATWG
/// URL spec treats as ending the authority early: a `#` fragment, a `?`
/// query, or a literal `\` (a path separator for a "special" scheme under
/// the WHATWG URL spec, which `url`/ureq follow). The hand-scan only ever
/// splits on `/`, so none of those three stop it from reading past them; its
/// `rsplit('@').next()` then finds the SMUGGLED `127.0.0.1` placed after the
/// delimiter, decides "loopback, secure" — while the real host ureq will
/// dial, in the clear, is the attacker-controlled `evil.invalid`. A
/// plaintext JWKS fetch is MITM-able: an on-path attacker substitutes
/// signing keys and forges any token this host will then accept.
///
/// Confirmed against `url::Url::parse` directly (not asserted by this crate,
/// since `url` is a real dependency and re-deriving its behavior here would
/// just be a second hand-rolled parser): for each of the three URLs below,
/// `.scheme()` is `"http"` and `.host()` is `Some(Domain("evil.invalid"))`
/// (the backslash case's `.path()` is even `"/@127.0.0.1/jwks"` — the `\`
/// became the authority/path boundary, exactly as WHATWG's "special scheme"
/// backslash rule specifies).
///
/// RED: `jwks_url_is_secure` (the hand-scan) returns `true` (secure) for all
/// three today; the ruled fix must return `false` for all three, matching
/// what `url::Url::parse` says ureq will actually dial.
#[test]
fn oidc_jwks_url_scheme_gate_matches_the_url_crate_host() {
    use crate::jwks_url_is_secure as ok;

    // `#` opens a URL fragment (RFC 3986 §3.5); the fragment is never part of
    // the authority and is never sent to the server at all.
    assert!(
        !ok("http://evil.invalid#@127.0.0.1/jwks"),
        "fragment-smuggled '@127.0.0.1' must not launder a remote host \
         (evil.invalid) as loopback-secure"
    );
    // `?` opens a URL query (RFC 3986 §3.4); same smuggle, via the query
    // component instead of the fragment.
    assert!(
        !ok("http://evil.invalid?@127.0.0.1/jwks"),
        "query-smuggled '@127.0.0.1' must not launder a remote host \
         (evil.invalid) as loopback-secure"
    );
    // A literal `\` is a path separator for a special scheme under the
    // WHATWG URL spec (which `url`/ureq follow) — it ends the authority at
    // `evil.invalid`, turning everything after it into the path.
    assert!(
        !ok(r"http://evil.invalid\@127.0.0.1/jwks"),
        "backslash-smuggled '@127.0.0.1' must not launder a remote host \
         (evil.invalid) as loopback-secure"
    );
}

/// F1: verdicts the ruled Phase-B fix (decide via `url::Url::parse(...)`,
/// scheme `https` → secure; scheme `http` → secure only for
/// `Domain("localhost")`, an `Ipv4` in 127.0.0.0/8, or `Ipv6` `::1`; a parse
/// failure or any other scheme → not secure) must reproduce UNCHANGED from
/// today's hand-scan — the exact "no differential" list named in the F1
/// brief. These stay green across the Phase-B fix; only
/// `oidc_jwks_url_scheme_gate_matches_the_url_crate_host` above is expected
/// to flip.
#[test]
fn oidc_jwks_url_scheme_gate_no_change_cases() {
    use crate::jwks_url_is_secure as ok;

    assert!(ok("https://idp.example/jwks"));
    assert!(ok("http://127.0.0.1:8080/jwks"));
    assert!(ok("http://localhost/jwks"));
    assert!(ok("http://[::1]/jwks"));
    assert!(!ok("http://idp.example/jwks")); // remote plaintext → refused
    assert!(!ok("ftp://idp.example/jwks")); // non-http(s) scheme → refused
    assert!(!ok("not a url at all")); // unparseable → refused
}

/// F1: verdicts that FLIP from the old hand-scan (refused) to the ruled
/// `url::Url::parse`-based fix (accepted). The `url` crate normalizes each of
/// these alternate loopback encodings to a genuine loopback `Ipv4`/`Ipv6`
/// host — confirmed directly against `url::Url::parse` in a scratch binary —
/// so the fetcher (ureq, via the same `url` crate) really does dial loopback
/// for all three. This is an intentional, safe widening (refuse → accept is
/// the safe direction; a MITM needs the accept → refuse direction, which does
/// not happen here), not a regression: none of these could ever resolve to a
/// remote host.
#[test]
fn oidc_jwks_url_scheme_gate_safe_widening_flips() {
    use crate::jwks_url_is_secure as ok;

    // Hex-octet-dotted IPv4 (`0x7f` = 127, shorthand `.1` = `.0.0.1`): url
    // normalizes to `Ipv4(127.0.0.1)`. Old hand-scan: false (not a literal
    // "127.0.0.1"/"localhost"/"::1" string) → refused. New: true.
    assert!(ok("http://0x7f.1/jwks"));
    // Shorthand dotted-quad IPv4 (`127.1` = `127.0.0.1`): url normalizes to
    // `Ipv4(127.0.0.1)`. Old: false → refused. New: true.
    assert!(ok("http://127.1/jwks"));
    // Full (unabbreviated) IPv6 loopback: url normalizes to `Ipv6(::1)`. Old:
    // false (hand-scan only matched the literal string "::1") → refused.
    // New: true.
    assert!(ok("http://[0:0:0:0:0:0:0:1]/jwks"));
}

/// F1: a trailing-dot FQDN (`localhost.`) is a DIFFERENT domain string from
/// `localhost` under `url::Url::parse` (`Domain("localhost.")`, not
/// `Domain("localhost")`) — so the ruled fix's literal-string comparison
/// refuses it, same verdict as the old hand-scan (which also never matched
/// "localhost." against its "localhost" literal). Not a flip: many resolvers
/// treat a trailing dot as an alias for the same name, but this decision is
/// made from the parsed host string alone, never DNS, so no inference is
/// drawn from that alias — fail-closed on the literal mismatch.
#[test]
fn oidc_jwks_url_scheme_gate_trailing_dot_localhost_refused() {
    use crate::jwks_url_is_secure as ok;

    assert!(!ok("http://localhost./jwks"));
}

/// F1 review I-1 (Important): the refuse direction of the typed `Ipv4`/
/// `Ipv6` arms was UNPINNED -- mutation M5 (replacing both match arms with
/// `=> true`, accepting plaintext `http://` to ANY IP literal, e.g. a
/// remote `http://203.0.113.9/jwks`) survived every OIDC/JWKS test in the
/// suite. The old hand-scan's literal `matches!(host, "127.0.0.1" |
/// "localhost" | "::1")` was immune to this class by construction (a typo'd
/// `=> true` there would still only match the three literal strings); the
/// new `is_loopback()` predicate is one edit away from a remote-plaintext
/// accept, and nothing was RED for it. These pin the refusal explicitly.
#[test]
fn oidc_jwks_url_scheme_gate_remote_ip_literals_refused() {
    use crate::jwks_url_is_secure as ok;

    // A documentation/example-range IPv4 (RFC 5737) and an example IPv6
    // (RFC 3849) -- neither is loopback, both must be refused.
    assert!(!ok("http://192.0.2.1/jwks"));
    assert!(!ok("http://[2001:db8::1]/jwks"));
    // The IPv4 "any" address and its IPv6 equivalent. `Ipv4Addr::is_loopback`/
    // `Ipv6Addr::is_loopback` are defined purely by address-range membership
    // (127.0.0.0/8, ::1) and do not special-case the unspecified address, so
    // both are refused by the current code -- REGARDLESS of the (nuanced,
    // platform-dependent) DIALING behavior: on this repo's Linux CI/dev
    // hosts, `connect()`ing to `0.0.0.0`/`[::]` is kernel-treated as
    // connecting to loopback (verified empirically: a socket bound to
    // `127.0.0.1`/`::1` DOES accept a connection dialed to `0.0.0.0`/`::`),
    // so this refusal is over-strict in the same safe direction as the
    // `::ffff:127.0.0.1` case below, not a case where dialing genuinely
    // reaches "anywhere". (The now-superseded wording here previously
    // described BINDING semantics -- "a listener bound to 0.0.0.0 accepts
    // connections from anywhere" -- which is true of a SERVER socket but
    // irrelevant to what a CLIENT actually dials.)
    assert!(!ok("http://0.0.0.0/jwks"));
    assert!(!ok("http://[::]/jwks"));
    // An IPv4-mapped IPv6 literal for loopback. `url::Url::parse` yields
    // `Host::Ipv6(::ffff:127.0.0.1)` (confirmed against the url crate
    // directly), and `Ipv6Addr::is_loopback()` is `false` for this form --
    // it only recognizes the unmapped `::1`. So this is REFUSED by the
    // current code, even though ureq would in fact dial a loopback address
    // for it (an over-strict refusal, safe direction, not a security hole:
    // it costs a legitimate dev/test configuration a working shortcut, it
    // never lets a remote host through).
    assert!(!ok("http://[::ffff:127.0.0.1]/jwks"));
}

/// F1 review m-1 (Minor): the accept->refuse flip (an `https://`-prefixed
/// URL that fails `url::Url::parse` outright, e.g. a raw unencoded `#`/`?`/
/// `/` inside userinfo) was previously pinned ONLY by three slow
/// integration tests in adr0100_b6_sec_log_hygiene.rs (each waits on a real
/// subprocess boot, ~10s apiece). These fast `--lib` pins cover the same
/// class directly against `jwks_url_is_secure`, so the flip is caught in
/// milliseconds, not tens of seconds.
#[test]
fn oidc_jwks_url_scheme_gate_unparseable_https_refused() {
    use crate::jwks_url_is_secure as ok;

    // A raw `#` inside what would be the password -- `url::Url::parse`
    // rejects this outright (the authority is cut at the byte before it,
    // leaving an invalid, host-less remainder).
    assert!(!ok("https://u:p#w@idp.example/jwks"));
    // An out-of-range port fails to parse as a URL at all.
    assert!(!ok("https://idp.example:99999/jwks"));
    // No host at all.
    assert!(!ok("https://"));
}

// =========================================================================
// OPTIONS on verbs + repo-doc fallback
// =========================================================================

#[tokio::test]
async fn options_on_verbs_and_unknown() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=opt:fn&kind=function", &demo).await;
    deploy_demo(&st, "verb=opt:act", &demo).await;

    let (s, h, _) = send(
        &st,
        Request::builder()
            .method("OPTIONS")
            .uri("/v1/opt:fn")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert!(h
        .get(header::ALLOW)
        .unwrap()
        .to_str()
        .unwrap()
        .contains("GET"));

    let (s, h, _) = send(
        &st,
        Request::builder()
            .method("OPTIONS")
            .uri("/v1/opt:act")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert!(h
        .get(header::ALLOW)
        .unwrap()
        .to_str()
        .unwrap()
        .contains("POST"));

    // OPTIONS on an unknown verb → 404.
    let (s, _, _) = send(
        &st,
        Request::builder()
            .method("OPTIONS")
            .uri("/v1/no:such")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

// =========================================================================
// Caller identity in the scripting tiers (ADR-0027)
// =========================================================================

const ID_CLAIMS: &str = r#"{"sub":"alice","exp":9999999999,"roles":["editor","admin"],"scope":"read write","groups":["builders","mods"],"dept":"eng"}"#;

#[tokio::test]
async fn js_caller_identity() {
    // A JS verb reads its caller via the ambient `caller.*` globals (ADR-0027):
    // subject / isAnonymous / roles / scopes / claim, with no grant.
    let st = match js_auth_state() {
        Some(s) => s,
        None => return,
    };
    let alice = mint(ID_CLAIMS);
    let src = "function invoke(i){\
        if(i=='who') return caller.subject()||'anon';\
        if(i=='anon') return String(caller.isAnonymous());\
        if(i=='roles') return caller.roles().join(',');\
        if(i=='scopes') return caller.scopes().join(',');\
        if(i=='groups') return caller.groups().join(',');\
        if(i=='dept') return caller.claim('dept')||'<none>';\
        return 'x'; }";
    let (s, b) = upload_src_as(
        &st,
        "verb=jid:who&kind=action&lang=text/javascript&exec=public",
        &alice,
        "text/javascript",
        src,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");

    let (s, b) = post_as(&st, "/v1/jid:who", &alice, b"who").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(b, "alice");
    let (_, b) = post_as(&st, "/v1/jid:who", &alice, b"anon").await;
    assert_eq!(b, "false");
    let (_, b) = post_as(&st, "/v1/jid:who", &alice, b"roles").await;
    assert!(b.contains("editor") && b.contains("admin"), "roles: {b}");
    let (_, b) = post_as(&st, "/v1/jid:who", &alice, b"scopes").await;
    assert!(b.contains("read") && b.contains("write"), "scopes: {b}");
    let (_, b) = post_as(&st, "/v1/jid:who", &alice, b"groups").await;
    assert!(b.contains("builders") && b.contains("mods"), "groups: {b}");
    let (_, b) = post_as(&st, "/v1/jid:who", &alice, b"dept").await;
    assert_eq!(b, "eng");

    // Anonymous caller through the JS bridge.
    let (_, b) = post(&st, "/v1/jid:who", b"who").await;
    assert_eq!(b, "anon");
    let (_, b) = post(&st, "/v1/jid:who", b"anon").await;
    assert_eq!(b, "true");

    // The descriptor surfaces identity as an effective (ambient) interface.
    let (_, disc) = get(&st, "/.well-known/restact").await;
    let v: serde_json::Value = serde_json::from_str(&disc).unwrap();
    let entry = v["verbs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["route"] == "jid:who")
        .unwrap();
    let ifaces = entry["verb"]["capabilities"]["interfaces"]
        .as_array()
        .unwrap();
    assert!(
        ifaces.iter().any(|i| i == "rest-act:plugin/identity"),
        "manifest: {ifaces:?}"
    );
}

#[tokio::test]
async fn wildcard_compose_and_runs_as_owner() {
    // ADR-0043 + ADR-0044, the MOO demo's `:accept` veto shape end-to-end: a
    // dispatcher action declares the dynamic edge `*:accept` and composes into a
    // destination's `:accept`, which is deployed `runs_as=owner` so it can
    // enforce its veto with the OWNER's authority (write an owner-gated prop)
    // no matter who invoked the dispatcher.
    let st = match js_auth_state() {
        Some(s) => s,
        None => return,
    };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);

    // Alice's box:accept — runs-as-owner: records the candidate in an
    // owner-writable prop and reports the identity the frame acts as.
    let accept = r#"function invoke(i){ obj.set("lastAccepted", String(i)); return caller.subject()||"anon"; }"#;
    let (s, b) = upload_src_as(
        &st,
        "verb=box:accept&kind=action&runs_as=owner&lang=text/javascript&exec=public",
        &alice,
        "text/javascript",
        accept,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let s = put_json_as(
        &st,
        "/v1/box:accept/props",
        &alice,
        br#"[{"name":"lastAccepted","acl":{"read":["public"],"write":["owner"]}}]"#,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    // Seed the object so $owner = alice.
    assert_eq!(
        put_json_as(&st, "/v1/box", &alice, br#"{"note":"x"}"#).await,
        StatusCode::NO_CONTENT
    );

    // The descriptor advertises the authority switch.
    let (_, disc) = get(&st, "/.well-known/restact").await;
    let v: serde_json::Value = serde_json::from_str(&disc).unwrap();
    let entry = v["verbs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["route"] == "box:accept")
        .unwrap();
    assert_eq!(entry["verb"]["runsAs"], "owner", "descriptor: {entry}");

    // Bob invokes it DIRECTLY: inside, the frame acts as alice — the identity
    // capability reports the owner and the owner-gated write lands.
    let (s, b) = post_as(&st, "/v1/box:accept", &bob, b"sword").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b, "alice", "the frame runs as the owner, not the invoker");
    let (_, repr) = get_as(&st, "/v1/box", &bob).await;
    assert!(repr.contains("sword"), "owner-gated write landed: {repr}");
    // Bob's own authority still can't write that prop through the data plane.
    let s = put_json_as(&st, "/v1/box", &bob, br#"{"lastAccepted":"hax"}"#).await;
    assert_eq!(
        s,
        StatusCode::FORBIDDEN,
        "the ACL still gates the real caller's writes"
    );

    // Control: the same verb WITHOUT the flag runs as the caller — bob's
    // authority fails the owner-gated write and the invocation aborts.
    let (s, b) = upload_src_as(
        &st,
        "verb=box:acceptAsCaller&kind=action&lang=text/javascript&exec=public",
        &alice,
        "text/javascript",
        accept,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = post_as(&st, "/v1/box:acceptAsCaller", &bob, b"axe").await;
    assert_ne!(
        s,
        StatusCode::OK,
        "runs-as-caller must be refused the owner-gated write: {b}"
    );

    // Wildcard dispatcher (ADR-0043): `go` declares `*:accept` and composes a
    // CALLER-CHOSEN destination's :accept.
    let go = r#"function invoke(i){ return compose(String(i)+":accept", "viaGo"); }"#;
    let (s, b) = upload_src_as(
        &st,
        "verb=hall:go&kind=action&calls=*:accept&lang=text/javascript&exec=public",
        &alice,
        "text/javascript",
        go,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = post_as(&st, "/v1/hall:go", &bob, b"box").await;
    assert_eq!(
        s,
        StatusCode::OK,
        "dynamic dispatch through the pattern: {b}"
    );
    assert_eq!(
        b, "alice",
        "the composed runs-as-owner callee acts as its owner"
    );

    // Deny-by-default holds: an edge OUTSIDE the pattern is refused.
    let other = r#"function invoke(i){ return compose("box:acceptAsCaller", "x"); }"#;
    let (s, b) = upload_src_as(
        &st,
        "verb=hall:goOther&kind=action&calls=*:accept&lang=text/javascript&exec=public",
        &alice,
        "text/javascript",
        other,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = post_as(&st, "/v1/hall:goOther", &bob, b"x").await;
    assert_ne!(s, StatusCode::OK, "an undeclared edge stays refused: {b}");
    assert!(b.contains("not-declared"), "deny-by-default: {b}");

    // C2: a FUNCTION may not declare a dynamic edge (statically uncheckable).
    let f = r#"function invoke(i){ return "f"; }"#;
    let (s, b) = upload_src_as(
        &st,
        "verb=fx:probe&kind=function&calls=*:accept&lang=text/javascript&exec=public",
        &alice,
        "text/javascript",
        f,
    )
    .await;
    assert_eq!(
        s,
        StatusCode::BAD_REQUEST,
        "function + wildcard must be rejected: {b}"
    );
    // Malformed pattern → 400 too.
    let (s, b) = upload_src_as(
        &st,
        "verb=fx:probe2&kind=action&calls=rooms/*:accept&lang=text/javascript&exec=public",
        &alice,
        "text/javascript",
        f,
    )
    .await;
    assert_eq!(
        s,
        StatusCode::BAD_REQUEST,
        "partial-path glob must be rejected: {b}"
    );
    // An invalid runs_as token → 400.
    let (s, b) = upload_src_as(
        &st,
        "verb=fx:probe3&kind=action&runs_as=root&lang=text/javascript&exec=public",
        &alice,
        "text/javascript",
        f,
    )
    .await;
    assert_eq!(
        s,
        StatusCode::BAD_REQUEST,
        "runs_as=root must be rejected: {b}"
    );
}

// =========================================================================
// The frame originator — `identity.invoker()` under a deploy-time grant
// (ADR-0084, feature `identity-invoker`)
// =========================================================================

/// Reports both the ACTIVE principal (`caller.subject()`) and the frame
/// originator (`caller.invoker()`) as one JSON document, so every assertion
/// pins the exact contrast between the two.
const INVOKER_JS: &str = r#"function invoke(i){ return JSON.stringify({subj: caller.subject()||null, inv: caller.invoker()||null}); }"#;

#[tokio::test]
async fn invoker_equals_subject_in_an_unswitched_tree() {
    // Rule 2: "total within a granted frame, never trap" — in a tree with NO
    // authority switch, invoker() equals subject() for every caller, granted
    // and not-a-setuid-frame alike.
    let st = match js_auth_state() {
        Some(s) => s,
        None => return,
    };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    let (s, b) = upload_src_as(
        &st,
        "verb=plain/{id}:where&kind=function&lang=text/javascript&invoker=1&exec=public",
        &alice,
        "text/javascript",
        INVOKER_JS,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = get_as(&st, "/v1/plain/x1:where", &alice).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b, r#"{"subj":"alice","inv":"alice"}"#, "alice: invoker == subject");
    let (_, b) = get_as(&st, "/v1/plain/x1:where", &bob).await;
    assert_eq!(b, r#"{"subj":"bob","inv":"bob"}"#, "bob: invoker == subject too");
}

#[tokio::test]
async fn invoker_is_none_for_an_anonymous_originator() {
    // Rule 2: anonymous originator -> none, matching subject()'s own convention.
    let st = match js_auth_state() {
        Some(s) => s,
        None => return,
    };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let (s, b) = upload_src_as(
        &st,
        "verb=anon/{id}:where&kind=function&lang=text/javascript&invoker=1&exec=public",
        &alice,
        "text/javascript",
        INVOKER_JS,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = get(&st, "/v1/anon/x1:where").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b, r#"{"subj":null,"inv":null}"#, "anonymous: invoker is none");
}

#[tokio::test]
async fn invoker_is_the_frame_originator_not_the_active_principal() {
    // The load-bearing contrast (rule 1): under a `runs_as=owner` switch,
    // subject() reports the SWITCHED authority (the owner), while invoker()
    // reports the REAL caller who triggered the switch — the "who approved
    // this" value an audit trail needs, not the "who has authority now" value
    // subject() already gives.
    let st = match js_auth_state() {
        Some(s) => s,
        None => return,
    };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    let (s, b) = upload_src_as(
        &st,
        "verb=rao/{id}:where&kind=function&lang=text/javascript&runs_as=owner&invoker=1&exec=public",
        &alice,
        "text/javascript",
        INVOKER_JS,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    // bob triggers alice's setuid verb: the frame runs AS alice, but invoker()
    // still names bob — the real trigger, not the code's authority.
    let (s, b) = get_as(&st, "/v1/rao/x1:where", &bob).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(
        b, r#"{"subj":"alice","inv":"bob"}"#,
        "the frame acts as alice; the originator is bob"
    );
    // alice invoking her own setuid verb: authority and origin coincide (the
    // one genuinely ambiguous case the ADR calls harmless).
    let (_, b) = get_as(&st, "/v1/rao/x2:where", &alice).await;
    assert_eq!(b, r#"{"subj":"alice","inv":"alice"}"#);
    // Anonymous can still trigger it (execute policy defaults to public): the
    // frame still runs as alice, but the anonymous originator reads none —
    // ANONYMOUS overrides even a switched, granted frame (rule 2).
    let (_, b) = get(&st, "/v1/rao/x3:where").await;
    assert_eq!(
        b, r#"{"subj":"alice","inv":null}"#,
        "anonymous originator reads none even through a switch"
    );
}

#[tokio::test]
async fn invoker_is_none_when_the_verb_lacks_the_grant() {
    // Deny-by-default (rule 3 / the grant's own point): a `runs_as=owner` verb
    // that never opted into `?invoker=1` reads none for EVERY caller —
    // indistinguishable from an anonymous originator, by design, on EVERY
    // path (direct invocation here; composition + accessor dispatch below).
    let st = match js_auth_state() {
        Some(s) => s,
        None => return,
    };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    let (s, b) = upload_src_as(
        &st,
        // Deliberately NO `invoker=1` — otherwise identical to the granted case.
        "verb=rao2/{id}:where&kind=function&lang=text/javascript&runs_as=owner&exec=public",
        &alice,
        "text/javascript",
        INVOKER_JS,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = get_as(&st, "/v1/rao2/x1:where", &bob).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(
        b, r#"{"subj":"alice","inv":null}"#,
        "ungranted: the frame still switches, but invoker() stays none"
    );
    // POSITIVE CONTROL: the same script, granted, at a sibling route DOES
    // report bob — pinning that the null above is the grant, not a broken probe.
    let (s, b) = upload_src_as(
        &st,
        "verb=rao2/{id}:granted&kind=function&lang=text/javascript&runs_as=owner&invoker=1&exec=public",
        &alice,
        "text/javascript",
        INVOKER_JS,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (_, b) = get_as(&st, "/v1/rao2/x1:granted", &bob).await;
    assert_eq!(b, r#"{"subj":"alice","inv":"bob"}"#, "control: granted -> bob");
}

#[tokio::test]
async fn invoker_does_not_re_anchor_on_a_nested_switch() {
    // The other load-bearing case (rule 1's whole argument): a SECOND
    // `runs_as=owner` frame deeper in the tree must NOT re-anchor invoker() to
    // the intermediate frame's owner — it stays the tree's real ROOT caller
    // through every switch, however many.
    let st = match js_auth_state() {
        Some(s) => s,
        None => return,
    };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    let charlie = mint(r#"{"sub":"charlie","exp":9999999999}"#);
    // The INNER frame: charlie's own setuid, granted verb.
    let (s, b) = upload_src_as(
        &st,
        "verb=nest/{id}:inner&kind=function&lang=text/javascript&runs_as=owner&invoker=1&exec=public",
        &charlie,
        "text/javascript",
        INVOKER_JS,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    // The OUTER frame: alice's own setuid verb, composing into charlie's.
    let outer = r#"function invoke(i){ return compose("nest/x9:inner", i); }"#;
    let (s, b) = upload_src_as(
        &st,
        "verb=nestout:outer&kind=function&lang=text/javascript&runs_as=owner&calls=nest/x9:inner&exec=public",
        &alice,
        "text/javascript",
        outer,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    // bob triggers the OUTER frame (switches to alice), which composes into
    // the INNER frame (switches AGAIN, to charlie). The inner frame's own
    // subject is charlie (its own switch); its invoker is STILL bob — the
    // very first, outermost caller — never re-anchored to alice.
    let (s, b) = get_as(&st, "/v1/nestout:outer", &bob).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(
        b, r#"{"subj":"charlie","inv":"bob"}"#,
        "a nested switch must not re-anchor the frame originator"
    );
}

#[tokio::test]
async fn invoker_reads_the_registrant_in_a_server_initiated_tree() {
    // Rule 3: a lifecycle hook has no external caller — its originator is the
    // REGISTRANT (the hook's own owner), never whoever's write happened to
    // trigger it. Bob's PUT fires alice's hook; the hook must report ALICE,
    // not bob — bob is invisible inside a server-initiated tree.
    let st = match js_auth_state() {
        Some(s) => s,
        None => return,
    };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    let hook = r#"function invoke(i){
        obj.setAt("hookwitness", "saw", JSON.stringify({subj: caller.subject()||null, inv: caller.invoker()||null}));
        return "ok";
    }"#;
    let (s, b) = upload_src_as(
        &st,
        "verb=hki/{id}:onCreate&kind=action&lang=text/javascript&invoker=1",
        &alice,
        "text/javascript",
        hook,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let s = put_json_as(&st, "/v1/hki/z1", &bob, br#"{"v":"1"}"#).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (_, b) = get(&st, "/v1/hookwitness").await;
    assert!(
        b.contains(r#""saw":"{\"subj\":\"alice\",\"inv\":\"alice\"}""#),
        "the hook's originator is its OWN registrant (alice), never bob's triggering write: {b}"
    );
}

#[tokio::test]
async fn invoker_grant_is_evaluated_per_frame_not_inherited() {
    // Rule 4: the grant is a property of the READING verb's OWN deploy, not
    // inherited down (or up) a compose tree — in EITHER direction.
    let st = match js_auth_state() {
        Some(s) => s,
        None => return,
    };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let dave = mint(r#"{"sub":"dave","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);

    // (a) A GRANTED callee composed into by an UNGRANTED caller still reads
    // the originator — the caller's own lack of a grant doesn't withhold it.
    let (s, b) = upload_src_as(
        &st,
        "verb=frm/{id}:granted&kind=function&lang=text/javascript&runs_as=owner&invoker=1&exec=public",
        &dave,
        "text/javascript",
        INVOKER_JS,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let ungranted_caller = r#"function invoke(i){ return compose("frm/x1:granted", i); }"#;
    let (s, b) = upload_src_as(
        &st,
        "verb=frmu:ungrantedCaller&kind=function&lang=text/javascript&calls=frm/x1:granted&exec=public",
        &alice,
        "text/javascript",
        ungranted_caller,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = get_as(&st, "/v1/frmu:ungrantedCaller", &bob).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(
        b, r#"{"subj":"dave","inv":"bob"}"#,
        "a granted callee reads the originator regardless of its caller's own grant"
    );

    // (b) The converse: an UNGRANTED callee composed into by a GRANTED caller
    // still reads none — a caller's own grant does not extend to its callee.
    let (s, b) = upload_src_as(
        &st,
        "verb=frm/{id}:ungranted&kind=function&lang=text/javascript&runs_as=owner&exec=public",
        &dave,
        "text/javascript",
        INVOKER_JS,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let granted_caller = r#"function invoke(i){ return compose("frm/x2:ungranted", i); }"#;
    let (s, b) = upload_src_as(
        &st,
        "verb=frmg:grantedCaller&kind=function&lang=text/javascript&runs_as=owner&invoker=1&calls=frm/x2:ungranted&exec=public",
        &alice,
        "text/javascript",
        granted_caller,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (_, b) = get_as(&st, "/v1/frmg:grantedCaller", &bob).await;
    assert_eq!(
        b, r#"{"subj":"dave","inv":null}"#,
        "an ungranted callee reads none even under a granted caller"
    );
}

#[tokio::test]
async fn invoker_resolves_through_accessor_dispatch() {
    // A bare-path GET dispatches to the `:get` accessor, which still resolves
    // through the same `invoke_core` spine — the originator survives.
    let st = match js_auth_state() {
        Some(s) => s,
        None => return,
    };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    let (s, b) = upload_src_as(
        &st,
        "verb=acc3/{id}:get&kind=function&lang=text/javascript&runs_as=owner&invoker=1&exec=public",
        &alice,
        "text/javascript",
        INVOKER_JS,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = get_as(&st, "/v1/acc3/x1", &bob).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(
        b, r#"{"subj":"alice","inv":"bob"}"#,
        "accessor dispatch still resolves the frame originator"
    );
}

#[tokio::test]
async fn invoker_grant_is_descriptor_visible() {
    // ADR-0084's disclosure argument rests entirely on this: a caller can
    // inspect the grant BEFORE invoking. Advertised as `invoker: true`;
    // absent (not `false`) when not granted, mirroring `runsAs`'s own
    // absent-means-default convention.
    let st = match js_auth_state() {
        Some(s) => s,
        None => return,
    };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let (s, b) = upload_src_as(
        &st,
        "verb=desc:granted&kind=function&lang=text/javascript&invoker=1",
        &alice,
        "text/javascript",
        INVOKER_JS,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = upload_src_as(
        &st,
        "verb=desc:ungranted&kind=function&lang=text/javascript",
        &alice,
        "text/javascript",
        INVOKER_JS,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");

    let (_, disc) = get(&st, "/.well-known/restact").await;
    let v: serde_json::Value = serde_json::from_str(&disc).unwrap();
    let entry = |route: &str| {
        v["verbs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["route"] == route)
            .unwrap_or_else(|| panic!("{route} missing from discovery: {disc}"))
            .clone()
    };
    assert_eq!(entry("desc:granted")["verb"]["invoker"], true, "{disc}");
    assert!(
        entry("desc:ungranted")["verb"].get("invoker").is_none(),
        "ungranted must OMIT the field, not carry `invoker:false`: {disc}"
    );

    // The discovery-wide token also advertises the capability's mere presence.
    assert!(disc.contains("identity-invoker"), "{disc}");
}

#[tokio::test]
async fn schedules_and_subscriptions_register_and_fire() {
    // ADR-0045 (the ADR-0014 remainder): schedules + topic subscriptions as
    // owner-scoped registered resources, fired through the Executor seam under
    // REGISTRANT authority. The loops are thin wrappers over
    // `fire_due_schedules`/`deliver_event`, driven here deterministically.
    let st = match js_auth_state() {
        Some(s) => s,
        None => return,
    };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);

    // The target action: counts its firings in its bound object's data.
    let tick = r#"function invoke(i){ var n = Number(obj.get("count")||"0")+1; obj.set("count", String(n)); return String(n); }"#;
    let (s, b) = upload_src_as(
        &st,
        "verb=npc:tick&kind=action&lang=text/javascript",
        &alice,
        "text/javascript",
        tick,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    // An owner-only target someone ELSE tries to register against (403), and a
    // function target (400).
    let f = r#"function invoke(i){ return "f"; }"#;
    let (s, b) = upload_src_as(
        &st,
        "verb=npc:ownerOnly&kind=action&exec=owner&lang=text/javascript",
        &alice,
        "text/javascript",
        f,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = upload_src_as(
        &st,
        "verb=npc:peek&kind=function&lang=text/javascript",
        &alice,
        "text/javascript",
        f,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");

    // Validation: anonymous (auth configured) -> 401; unresolvable / function /
    // below-floor -> 400; a target the registrant's subject-only authority can't
    // execute -> 403 (fail fast -- it would never fire).
    let (s, _) = post(
        &st,
        "/v1/schedules",
        br#"{"target":"npc:tick","intervalSeconds":10}"#,
    )
    .await;
    assert_eq!(
        s,
        StatusCode::UNAUTHORIZED,
        "anonymous registration under auth"
    );
    let (s, _) = post_as(
        &st,
        "/v1/schedules",
        &alice,
        br#"{"target":"no:such","intervalSeconds":10}"#,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = post_as(
        &st,
        "/v1/schedules",
        &alice,
        br#"{"target":"npc:peek","intervalSeconds":10}"#,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "a function target is refused");
    let (s, _) = post_as(
        &st,
        "/v1/schedules",
        &alice,
        br#"{"target":"npc:tick","intervalSeconds":1}"#,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "below the interval floor");
    let (s, b) = post_as(
        &st,
        "/v1/schedules",
        &bob,
        br#"{"target":"npc:ownerOnly","intervalSeconds":10}"#,
    )
    .await;
    assert_eq!(
        s,
        StatusCode::FORBIDDEN,
        "bob can't register alice's owner-only verb: {b}"
    );

    // Register a valid schedule as alice.
    let (s, b) = post_as(
        &st,
        "/v1/schedules",
        &alice,
        br#"{"target":"npc:tick","intervalSeconds":10}"#,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let rec: serde_json::Value = serde_json::from_str(&b).unwrap();
    let sched_id = rec["id"].as_str().unwrap().to_string();
    assert_eq!(rec["owner"], "alice");
    assert_eq!(rec["intervalSeconds"], 10);

    // Owner-scoping: alice lists/reads it; bob sees nothing (404, no oracle).
    let (s, lb) = get_as(&st, "/v1/schedules", &alice).await;
    assert_eq!(s, StatusCode::OK);
    assert!(lb.contains(&sched_id), "{lb}");
    let (_, lb) = get_as(&st, "/v1/schedules", &bob).await;
    assert!(
        !lb.contains(&sched_id),
        "bob must not see alice's schedule: {lb}"
    );
    let (s, _) = get_as(&st, &format!("/v1/schedules/{sched_id}"), &bob).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = get_as(&st, &format!("/v1/schedules/{sched_id}"), &alice).await;
    assert_eq!(s, StatusCode::OK);

    // Firing: not due yet at +5s; due at +10s; the same instant doesn't
    // double-fire; due again at +20s.
    let t0 = crate::store::now_unix();
    assert_eq!(
        crate::registrations::fire_due_schedules(&st, t0 + 5).await,
        0
    );
    assert_eq!(
        crate::registrations::fire_due_schedules(&st, t0 + 10).await,
        1
    );
    assert_eq!(
        crate::registrations::fire_due_schedules(&st, t0 + 10).await,
        0,
        "no double-fire"
    );
    assert_eq!(
        crate::registrations::fire_due_schedules(&st, t0 + 20).await,
        1
    );
    // The target ran under ALICE's (registrant) authority and wrote its object.
    let (s, repr) = get_as(&st, "/v1/npc", &alice).await;
    assert_eq!(s, StatusCode::OK, "{repr}");
    assert!(
        repr.contains(r#""count":"2""#),
        "two firings landed: {repr}"
    );

    // Subscriptions: topic-bound, optional event filter, min-gap rate limit.
    // ADR-0110: the topic object must exist (and be readable by the
    // registrant) before a subscription can bind it.
    assert_eq!(
        put_json_as(&st, "/v1/rooms/bar", &alice, b"{}").await,
        StatusCode::NO_CONTENT,
        "create the topic object first"
    );
    let (s, b) = post_as(
        &st,
        "/v1/subscriptions",
        &alice,
        br#"{"topic":"rooms/bar","target":"npc:tick","event":"say"}"#,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let ev_say = crate::events::Event {
        seq: 1,
        topic: "rooms/bar".into(),
        name: "say".into(),
        data: "hi".into(),
        ..Default::default()
    };
    let ev_enter = crate::events::Event {
        name: "enter".into(),
        seq: 2,
        ..ev_say.clone()
    };
    let ev_other_topic = crate::events::Event {
        topic: "rooms/cafe".into(),
        seq: 3,
        ..ev_say.clone()
    };
    // The event filter and the topic must both match.
    assert_eq!(
        crate::registrations::deliver_event(&st, &ev_enter).await,
        0,
        "filtered by event name"
    );
    assert_eq!(
        crate::registrations::deliver_event(&st, &ev_other_topic).await,
        0,
        "different topic"
    );
    assert_eq!(
        crate::registrations::deliver_event(&st, &ev_say).await,
        1,
        "matching event fires"
    );
    // The min-gap rate limit drops an immediate re-fire (the loop bound).
    assert_eq!(
        crate::registrations::deliver_event(&st, &ev_say).await,
        0,
        "inside the min gap"
    );
    let (_, repr) = get_as(&st, "/v1/npc", &alice).await;
    assert!(
        repr.contains(r#""count":"3""#),
        "the subscription firing landed: {repr}"
    );

    // DELETE is owner-scoped; a deleted schedule stops firing.
    let (s, _, _) = send(
        &st,
        Request::builder()
            .method("DELETE")
            .uri(format!("/v1/schedules/{sched_id}"))
            .header(header::AUTHORIZATION, format!("Bearer {bob}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::NOT_FOUND,
        "bob can't delete alice's schedule"
    );
    let (s, _, _) = send(
        &st,
        Request::builder()
            .method("DELETE")
            .uri(format!("/v1/schedules/{sched_id}"))
            .header(header::AUTHORIZATION, format!("Bearer {alice}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert_eq!(
        crate::registrations::fire_due_schedules(&st, t0 + 100).await,
        0,
        "deleted -> inert"
    );
}

#[tokio::test]
async fn atomic_invocation_commits_all_or_nothing() {
    // ADR-0046 (`RESTACT_CONSISTENCY=atomic-invocation`): ALL the data a single
    // invocation mutates — the bound object's buffered writes AND foreign
    // `set-at` targets (buffered in this mode) — commits on normal return and is
    // DISCARDED in full on a trap. Foreign reads see this invocation's own
    // writes pre-commit (read-your-writes).
    let st = match js_atomic_state() {
        Some(s) => s,
        None => return,
    };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);

    // A two-party "trade": a bound write + a foreign write, atomically.
    let src = r#"function invoke(i){
        obj.set("gold", "10");
        obj.setAt("vault/1", "holder", "alice");
        if (String(i) === "boom") throw new Error("abort the trade");
        return obj.getAt("vault/1", "holder") || "none";
    }"#;
    let (s, b) = upload_src_as(
        &st,
        "verb=bank:trade&kind=action&lang=text/javascript",
        &alice,
        "text/javascript",
        src,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");

    // Trap: NOTHING lands — neither the bound write nor the foreign one. Both
    // objects were never created (404), not half-written.
    let (s, b) = post_as(&st, "/v1/bank:trade", &alice, b"boom").await;
    assert_ne!(s, StatusCode::OK, "the trap must surface: {b}");
    let (s, _) = get_as(&st, "/v1/bank", &alice).await;
    assert_eq!(
        s,
        StatusCode::NOT_FOUND,
        "bound write discarded with the trap"
    );
    let (s, _) = get_as(&st, "/v1/vault/1", &alice).await;
    assert_eq!(
        s,
        StatusCode::NOT_FOUND,
        "foreign set-at discarded with the trap"
    );

    // Success: the whole set lands, and the in-flight read already saw the
    // buffered foreign write (read-your-writes).
    let (s, b) = post_as(&st, "/v1/bank:trade", &alice, b"ok").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(
        b, "alice",
        "get-at reads this invocation's own buffered foreign write"
    );
    let (s, repr) = get_as(&st, "/v1/bank", &alice).await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        repr.contains(r#""gold":"10""#),
        "bound write committed: {repr}"
    );
    let (s, repr) = get_as(&st, "/v1/vault/1", &alice).await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        repr.contains(r#""holder":"alice""#),
        "foreign write committed: {repr}"
    );
    // The foreign commit kept the data-plane PUT semantics: first-writer-owns.
    let (_, repr) = get_as(&st, "/v1/vault/1?meta=policy", &alice).await;
    assert!(
        repr.contains(r#""owner":"alice""#),
        "foreign commit stamped $owner: {repr}"
    );
}

#[tokio::test]
async fn atomic_invocation_refuses_set_at_if() {
    // ADR-0046's amendment (2026-08-08): `set-at-if` is refused inside an
    // atomic-invocation frame — no compare, no write — because ADR-0061's
    // always-synchronous CAS commit cannot join a buffered frame (a mere trap,
    // no crash needed, would otherwise durably commit a CAS reference ahead of
    // its still-buffered referent; see ADR-0046's set-at-if amendment). The
    // guest sees `unsupported-consistency` and the target property is never
    // created.
    let st = match js_atomic_state() {
        Some(s) => s,
        None => return,
    };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);

    // Catch the host error INLINE (rather than letting it trap the invocation)
    // so this proves `set-at-if` ITSELF performs no compare and no write —
    // independent of the atomic frame's own separate all-or-nothing
    // discard-on-trap mechanism.
    let src = r#"function invoke(i){
        try {
            obj.setAtIf("cas/refused", "v", "X", undefined);
            return "no-error";
        } catch (e) {
            return String((e && e.message) || "");
        }
    }"#;
    let (s, b) = upload_src_as(
        &st,
        "verb=cas:refused&kind=action&lang=text/javascript",
        &alice,
        "text/javascript",
        src,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");

    let (s, b) = post_as(&st, "/v1/cas:refused", &alice, b"go").await;
    assert_eq!(
        s,
        StatusCode::OK,
        "the invocation itself must not trap: {b}"
    );
    assert!(
        b.contains("unsupported-consistency"),
        "the guest must see the unsupported-consistency code: {b}"
    );

    // No compare, no write: the target property was never created.
    let (s, _) = get_as(&st, "/v1/cas/refused", &alice).await;
    assert_eq!(
        s,
        StatusCode::NOT_FOUND,
        "set-at-if under atomic-invocation must write nothing"
    );
}

// NOTE: the token-withdrawal half (discovery omits `object-cas` at the
// `atomic-invocation` level) is deliberately NOT an in-crate unit test here.
// Discovery's `"consistency"` field — and, by this amendment, the `object-cas`
// gate beside it — reads `consistency_from_env()` LIVE from the process
// environment (ADR-0046's own anti-drift pattern: the advert and the engine's
// commit strategy share one source), not a per-`AppState` captured flag the
// `js_atomic_state()` test seam can override. Mutating `RESTACT_CONSISTENCY`
// process-wide would race every other parallel `#[tokio::test]` in this crate
// (the same reason `set_atomic_invocation`/`set_hooks_enabled` exist as
// seams in the first place). Covered instead by `scripts/atomic-test.sh`,
// which starts its own subprocess per consistency level.

#[tokio::test]
async fn py_caller_identity() {
    // The Python tier exposes the same caller identity via the `caller` host
    // dataclass: caller.subject() / .is_anonymous() / .roles() / .claim(name).
    let st = match py_auth_state() {
        Some(s) => s,
        None => return,
    };
    let alice = mint(ID_CLAIMS);
    let src = "def invoke(i):\n\
        \x20   if i == 'who': return caller.subject() or 'anon'\n\
        \x20   if i == 'anon': return str(caller.is_anonymous())\n\
        \x20   if i == 'roles': return caller.roles()\n\
        \x20   if i == 'groups': return caller.groups()\n\
        \x20   if i == 'dept': return caller.claim('dept') or '<none>'\n\
        \x20   return 'x'\n";
    let (s, b) = upload_src_as(
        &st,
        "verb=pid:who&kind=action&lang=text/x-python&exec=public",
        &alice,
        "text/x-python",
        src,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");

    let (s, b) = post_as(&st, "/v1/pid:who", &alice, b"who").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(b, "alice");
    let (_, b) = post_as(&st, "/v1/pid:who", &alice, b"anon").await;
    assert_eq!(b, "False"); // Python str(False)
    let (_, b) = post_as(&st, "/v1/pid:who", &alice, b"roles").await;
    assert!(b.contains("editor") && b.contains("admin"), "roles: {b}");
    let (_, b) = post_as(&st, "/v1/pid:who", &alice, b"groups").await;
    assert!(b.contains("builders") && b.contains("mods"), "groups: {b}");
    let (_, b) = post_as(&st, "/v1/pid:who", &alice, b"dept").await;
    assert_eq!(b, "eng");

    // Anonymous caller through the Python bridge.
    let (_, b) = post(&st, "/v1/pid:who", b"who").await;
    assert_eq!(b, "anon");
    let (_, b) = post(&st, "/v1/pid:who", b"anon").await;
    assert_eq!(b, "True");
}

// =========================================================================
// Object-binding modes (ADR-0030)
// =========================================================================

#[tokio::test]
async fn object_binding_advertised_in_discovery() {
    // Default is implicit: the mode is reported, but the `object-binding` token names a
    // COUPLED mode, so an implicit host does not advertise it (restact#388).
    let st = fresh_state();
    let (s, body) = get(&st, "/.well-known/restact").await;
    assert_eq!(s, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["service"]["objectBinding"], "implicit");
    let feats = v["service"]["features"].as_array().unwrap();
    assert!(
        !feats.iter().any(|f| f == "object-binding"),
        "an implicit host must not advertise object-binding: {body}"
    );

    // A coupled server advertises its mode and the token.
    for (mode, name) in [
        (crate::policy::ObjectBinding::Strict, "strict"),
        (crate::policy::ObjectBinding::AutoCreate, "auto-create"),
    ] {
        let st = fresh_state_bound(mode);
        let (_, body) = get(&st, "/.well-known/restact").await;
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["service"]["objectBinding"], name);
        let feats = v["service"]["features"].as_array().unwrap();
        assert!(feats.iter().any(|f| f == "object-binding"), "{name} must advertise object-binding: {body}");
    }
}

#[tokio::test]
async fn object_binding_strict_refuses_verb_without_object() {
    // The deploy gate fires BEFORE the component is compiled, so a missing object
    // is a 409 even with dummy bytes — no built artifact required.
    let st = fresh_state_bound(crate::policy::ObjectBinding::Strict);
    let (s, body) = upload(
        &st,
        "verb=zzz:yyy",
        Some("application/wasm"),
        b"not a component",
    )
    .await;
    assert_eq!(
        s,
        StatusCode::CONFLICT,
        "strict should refuse a verb on a missing object: {body}"
    );
    assert!(
        body.contains("object-binding"),
        "restact_code should be object-binding: {body}"
    );

    // An unbound (service-root) verb has no concrete object to require → exempt:
    // it proceeds to compile and fails as an invalid component, NOT a 409.
    let (s, body) = upload(
        &st,
        "verb=:bulk",
        Some("application/wasm"),
        b"not a component",
    )
    .await;
    assert_eq!(
        s,
        StatusCode::BAD_REQUEST,
        "unbound verb is exempt from the gate: {body}"
    );
}

#[tokio::test]
async fn object_binding_strict_allows_after_object_created() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state_bound(crate::policy::ObjectBinding::Strict);
    // Missing object → refused.
    let (s, _) = upload(
        &st,
        "verb=zzz:yyy&kind=action",
        Some("application/wasm"),
        &demo,
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
    // Create the object, then the same deploy succeeds, and re-deploys stay green
    // (the object still exists — the gate never spuriously re-fires).
    assert_eq!(
        send(&st, put_json("/v1/zzz", br#"{"k":"v"}"#)).await.0,
        StatusCode::NO_CONTENT
    );
    deploy_demo(&st, "verb=zzz:yyy&kind=action", &demo).await;
    deploy_demo(&st, "verb=zzz:yyy&kind=action", &demo).await;
    // A second verb on the same existing object is fine too.
    deploy_demo(&st, "verb=zzz:other&kind=action", &demo).await;
}

#[tokio::test]
async fn object_binding_autocreate_materializes_object() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state_bound(crate::policy::ObjectBinding::AutoCreate);
    // Absent before deploy.
    assert_eq!(get(&st, "/v1/aaa").await.0, StatusCode::NOT_FOUND);
    deploy_demo(&st, "verb=aaa:do&kind=action", &demo).await;
    // GET now returns 200 {} (auto-created, empty, caller-owned).
    let (s, body) = get(&st, "/v1/aaa").await;
    assert_eq!(
        s,
        StatusCode::OK,
        "auto-created object should be GETable: {body}"
    );
    assert_eq!(body.trim(), "{}");
    // …and is listed in the object collection (anonymous-owned, anonymous caller).
    let (s, body) = get(&st, "/v1").await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        body.contains("\"aaa\""),
        "auto-created object should be listed: {body}"
    );
}

/// N4 (ADR-0109 D12): the reserved delegation namespace (`tokens/grants…`,
/// `tokens/exchange…`) is never materialized as an object by a verb deploy under
/// `auto-create`, exactly as the data plane refuses to write it. The verb itself
/// still deploys (201), and a sibling path (`tokens/grantsx`) still auto-creates.
#[tokio::test]
async fn n4_autocreate_never_materializes_reserved_delegation_objects() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state_bound(crate::policy::ObjectBinding::AutoCreate);
    deploy_demo(&st, "verb=tokens/grants:do&kind=action", &demo).await;
    deploy_demo(&st, "verb=tokens/grants/a:do&kind=action", &demo).await;
    deploy_demo(&st, "verb=tokens/exchange:do&kind=action", &demo).await;
    deploy_demo(&st, "verb=tokens/exchange/x:do&kind=action", &demo).await;
    deploy_demo(&st, "verb=tokens/grantsx:do&kind=action", &demo).await;
    for p in ["tokens/grants", "tokens/grants/a", "tokens/exchange", "tokens/exchange/x", "tokens/gr%61nts"] {
        let (s, body) = get(&st, &format!("/v1/{p}")).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{p} must not have been auto-created: {body}");
    }
    assert_eq!(get(&st, "/v1/tokens/grantsx").await.0, StatusCode::OK, "a sibling path still auto-creates");
}

#[tokio::test]
async fn object_binding_coupled_delete_cascades_to_verbs() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state_bound(crate::policy::ObjectBinding::AutoCreate);
    deploy_demo(&st, "verb=obj:act&kind=action", &demo).await;
    // The object exists (auto-created) and the verb's code is readable.
    assert_eq!(get(&st, "/v1/obj").await.0, StatusCode::OK);
    assert_eq!(get(&st, "/v1/obj:act/code").await.0, StatusCode::OK);
    // DELETE the object → 204, cascading to the bound verb (coupled mode).
    assert_eq!(delete(&st, "/v1/obj").await, StatusCode::NO_CONTENT);
    assert_eq!(
        get(&st, "/v1/obj").await.0,
        StatusCode::NOT_FOUND,
        "object gone"
    );
    assert_eq!(
        get(&st, "/v1/obj:act/code").await.0,
        StatusCode::NOT_FOUND,
        "verb cascade-deleted with its object"
    );
    // DELETE of a now-missing object → 404.
    assert_eq!(delete(&st, "/v1/obj").await, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn object_binding_implicit_delete_keeps_verbs() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state(); // implicit (default): planes are independent
                            // Deploy a verb (no backing object created) and PUT object data separately.
    deploy_demo(&st, "verb=obj:act&kind=action", &demo).await;
    assert_eq!(
        get(&st, "/v1/obj").await.0,
        StatusCode::NOT_FOUND,
        "no auto-create in implicit"
    );
    assert_eq!(
        send(&st, put_json("/v1/obj", br#"{"k":"v"}"#)).await.0,
        StatusCode::NO_CONTENT
    );
    // DELETE removes the data only — the verb survives (no cascade).
    assert_eq!(delete(&st, "/v1/obj").await, StatusCode::NO_CONTENT);
    assert_eq!(get(&st, "/v1/obj").await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        get(&st, "/v1/obj:act/code").await.0,
        StatusCode::OK,
        "implicit mode keeps the verb after object DELETE"
    );
}

#[tokio::test]
async fn object_binding_coupled_deploy_requires_object_ownership() {
    // The fix for cross-owner verb deletion: in a coupled mode, deploying a verb on
    // an EXISTING object requires authority to write it (you must own it), so every
    // verb on an object is owned by that object's owner and the DELETE cascade can
    // only remove verbs that owner controls.
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let store = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("exec");
    let st = mk_state_bound(
        Arc::new(exec),
        Some(TEST_SECRET.to_vec()),
        Default::default(),
        crate::policy::ObjectBinding::AutoCreate,
    );
    let st = with_reset_policy(st, &["sub:ops"]);
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    // Alice deploys a verb → auto-creates object `proj`, owned by Alice.
    let (s, b) = upload_as(&st, "verb=proj:a&kind=action", &alice, &demo).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    // Bob may NOT add a verb to Alice's object → 403 (no cross-owner verb table).
    let (s, b) = upload_as(&st, "verb=proj:b&kind=action", &bob, &demo).await;
    assert_eq!(
        s,
        StatusCode::FORBIDDEN,
        "bob must not deploy on alice's object: {b}"
    );
    // Alice can add another verb to her own object.
    let (s, b) = upload_as(&st, "verb=proj:c&kind=action", &alice, &demo).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    // An unbound (service-root) verb has no owning object to own; on an auth host
    // it is operator-only instead.
    let (s, b) = upload_as(&st, "verb=:bulk&kind=action", &bob, &demo).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "a root verb is operator-only: {b}");
    let ops = mint(r#"{"sub":"ops","exp":9999999999}"#);
    let (s, b) = upload_as(&st, "verb=:bulk&kind=action", &ops, &demo).await;
    assert_eq!(s, StatusCode::CREATED, "the operator deploys the root verb: {b}");

    // The UPDATE paths are gated the same way — Bob cannot modify a verb on Alice's
    // object via the verb-property plane (the gate runs before the verb's own write
    // policy, so its message names the object).
    let put_code = |tok: &str| {
        Request::builder()
            .method("PUT")
            .uri("/v1/proj:a/code")
            .header(header::AUTHORIZATION, format!("Bearer {tok}"))
            .header(header::CONTENT_TYPE, "application/wasm")
            .body(Body::from(demo.clone()))
            .unwrap()
    };
    let (s, _, b) = send(&st, put_code(&bob)).await;
    assert_eq!(
        s,
        StatusCode::FORBIDDEN,
        "bob must not PUT :code on alice's object"
    );
    assert!(
        String::from_utf8_lossy(&b).contains("may not define or modify"),
        "object-binding gate should fire first: {}",
        String::from_utf8_lossy(&b)
    );
    // Alice (the object owner) still can.
    assert_eq!(send(&st, put_code(&alice)).await.0, StatusCode::NO_CONTENT);
    // Bob also can't replace the policy or props of a verb on Alice's object.
    let put_policy = Request::builder()
        .method("PUT")
        .uri("/v1/proj:a/policy")
        .header(header::AUTHORIZATION, format!("Bearer {bob}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(&br#"{"owner":"bob"}"#[..]))
        .unwrap();
    assert_eq!(
        send(&st, put_policy).await.0,
        StatusCode::FORBIDDEN,
        "bob must not steal the verb via policy"
    );
}

#[tokio::test]
async fn object_binding_strict_blocks_shadow_create_via_put_code() {
    // PUT :verb/code can shadow-create a verb on the specific object in the path.
    // In strict mode that path must honor the same gate as deploy — you cannot
    // define a verb on an object that does not exist, even by shadowing an
    // inherited one.
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state_bound(crate::policy::ObjectBinding::Strict);
    // Create object `coll` and deploy a collection verb on it.
    assert_eq!(
        send(&st, put_json("/v1/coll", br#"{"k":"v"}"#)).await.0,
        StatusCode::NO_CONTENT
    );
    deploy_demo(&st, "verb=coll:do&kind=action", &demo).await;
    // `coll/9:do` resolves to `coll:do` by inheritance, but object `coll/9` does
    // not exist — a shadow-create via PUT :code must be refused (409), not slip
    // past the deploy gate.
    let req = Request::builder()
        .method("PUT")
        .uri("/v1/coll/9:do/code")
        .header(header::CONTENT_TYPE, "application/wasm")
        .body(Body::from(demo.clone()))
        .unwrap();
    let (s, _, b) = send(&st, req).await;
    assert_eq!(
        s,
        StatusCode::CONFLICT,
        "shadow-create on a missing object must 409: {}",
        String::from_utf8_lossy(&b)
    );
    // After creating coll/9, the shadow-create is allowed.
    assert_eq!(
        send(&st, put_json("/v1/coll/9", br#"{"k":"v"}"#)).await.0,
        StatusCode::NO_CONTENT
    );
    let req = Request::builder()
        .method("PUT")
        .uri("/v1/coll/9:do/code")
        .header(header::CONTENT_TYPE, "application/wasm")
        .body(Body::from(demo.clone()))
        .unwrap();
    assert_eq!(
        send(&st, req).await.0,
        StatusCode::NO_CONTENT,
        "shadow-create allowed once the object exists"
    );
}

#[tokio::test]
async fn object_binding_delete_owner_enforced_under_auth() {
    // Under auth, only the object's owner may delete it (mirrors the PUT ownership
    // rule). Uses the data plane's first-writer-owns semantics — no verb needed.
    let store = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("exec");
    let st = mk_state_bound(
        Arc::new(exec),
        Some(TEST_SECRET.to_vec()),
        Default::default(),
        crate::policy::ObjectBinding::Implicit,
    );
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    // Alice creates (owns) the object.
    let req = Request::builder()
        .method("PUT")
        .uri("/v1/owned")
        .header(header::AUTHORIZATION, format!("Bearer {alice}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(&br#"{"k":"v"}"#[..]))
        .unwrap();
    assert_eq!(send(&st, req).await.0, StatusCode::NO_CONTENT);
    // Bob may not delete Alice's object → 403.
    let req = Request::builder()
        .method("DELETE")
        .uri("/v1/owned")
        .header(header::AUTHORIZATION, format!("Bearer {bob}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&st, req).await.0, StatusCode::FORBIDDEN);
    // Alice can.
    let req = Request::builder()
        .method("DELETE")
        .uri("/v1/owned")
        .header(header::AUTHORIZATION, format!("Bearer {alice}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&st, req).await.0, StatusCode::NO_CONTENT);
}

// ---- Regression tests for the Phase-2 security findings (ADR-0030) -------

#[tokio::test]
async fn object_binding_strict_refuses_wildcard_rooted_verb() {
    // SEC-1: a wildcard-ROOTED route (`{id}:v`, `{id}/x:v`) binds to every entity
    // and owns no concrete object, so under a coupled mode it MUST be refused — not
    // silently exempted (which let it resolve and execute on other principals'
    // objects). A truly unbound (`:v`) verb stays exempt (it binds to root).
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state_bound(crate::policy::ObjectBinding::Strict);
    let (s, b) = upload(
        &st,
        "verb=%7Bid%7D:wild&kind=action",
        Some("application/wasm"),
        &demo,
    )
    .await;
    assert_eq!(
        s,
        StatusCode::CONFLICT,
        "wildcard-rooted verb must be refused under strict: {b}"
    );
    assert!(b.contains("object-binding"), "restact_code: {b}");
    let (s, _) = upload(
        &st,
        "verb=%7Bid%7D/cfg:set&kind=action",
        Some("application/wasm"),
        &demo,
    )
    .await;
    assert_eq!(
        s,
        StatusCode::CONFLICT,
        "nested leading-wildcard must also be refused"
    );
    // The exploit is actually closed: the wildcard verb is neither registered nor
    // invokable on ANY object. A 409 that still inserted the verb would re-open SEC-1
    // (it would then resolve and execute on every entity), so pin non-execution:
    // create an object and confirm `<obj>:wild` does not resolve.
    assert_eq!(
        send(&st, put_json("/v1/secret", br#"{"k":"v"}"#)).await.0,
        StatusCode::NO_CONTENT
    );
    let (s, _) = post(&st, "/v1/secret:wild", b"echo pwned").await;
    assert_eq!(
        s,
        StatusCode::NOT_FOUND,
        "wildcard verb must not be registered/executable on any object"
    );
    // Unbound service-root verb is still allowed (binds to root, owns nothing).
    deploy_demo(&st, "verb=:root&kind=action", &demo).await;
}

#[tokio::test]
async fn object_binding_delete_cascade_is_fail_closed_on_foreign_verb() {
    // SEC-2: the object-DELETE cascade must NOT remove a verb the caller could not
    // delete directly. Build a divergence (a verb on Alice's object owned by Bob)
    // WITHOUT an owner transfer (ADR-0111 removed it): seed the owner through the
    // store, as an operator-side `admin-reown` or a legacy record would leave it, and
    // confirm Alice's object DELETE is REFUSED rather than cascading Bob's verb away.
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let store = Arc::new(MemStore::new());
    let exec = Arc::new(WasmtimeExecutor::new(store.clone()).expect("exec"));
    let st = mk_state_bound(
        exec.clone(),
        Some(TEST_SECRET.to_vec()),
        Default::default(),
        crate::policy::ObjectBinding::AutoCreate,
    );
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    // Alice deploys a verb → auto-creates object `proj` (owned by Alice).
    assert_eq!(
        upload_as(&st, "verb=proj:v&kind=action", &alice, &demo)
            .await
            .0,
        StatusCode::CREATED
    );
    // Seed the divergence: the verb record on Alice's object is owned by Bob.
    let mut rec = store.deployment("proj:v").unwrap().expect("record exists");
    rec.owner = "bob".to_string();
    store.put_deployment(&rec).unwrap();
    exec.reload_route("proj:v");
    // A direct verb delete by Alice is now refused (the verb is Bob's)...
    let del_verb = Request::builder()
        .method("DELETE")
        .uri("/v1/proj:v/code")
        .header(header::AUTHORIZATION, format!("Bearer {alice}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&st, del_verb).await.0, StatusCode::FORBIDDEN);
    // ...and the object DELETE must NOT cascade it away either (fail-closed → 403).
    let del_obj = Request::builder()
        .method("DELETE")
        .uri("/v1/proj")
        .header(header::AUTHORIZATION, format!("Bearer {alice}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        send(&st, del_obj).await.0,
        StatusCode::FORBIDDEN,
        "object DELETE must be fail-closed when it would cascade a foreign-owned verb"
    );
    // The verb survived.
    assert_eq!(
        get_as(&st, "/v1/proj:v/code", &bob).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn object_binding_gate_guards_verb_writes_independent_of_verb_policy() {
    // Drift guard (A-H1 / T-H3): the coupled-mode object gate must stand on its OWN,
    // not lean on the verb's per-policy `deny(Write)`. Make Alice's verb world-
    // writable so `deny(Write)` would admit Bob — then every verb-MUTATING property
    // write by Bob on Alice's object MUST still be refused by the object gate. If the
    // gate is ever removed or `is_verb_mutation` drifts (a mutating route added
    // ungated), one of these assertions flips to success, failing the test.
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let store = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("exec");
    let st = mk_state_bound(
        Arc::new(exec),
        Some(TEST_SECRET.to_vec()),
        Default::default(),
        crate::policy::ObjectBinding::AutoCreate,
    );
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    // Alice deploys (auto-creates object `ob`) and opens the verb to world-write.
    assert_eq!(
        upload_as(&st, "verb=ob:v&kind=action", &alice, &demo)
            .await
            .0,
        StatusCode::CREATED
    );
    let open = Request::builder()
        .method("PUT")
        .uri("/v1/ob:v/policy")
        .header(header::AUTHORIZATION, format!("Bearer {alice}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(&br#"{"read":"public","write":"public"}"#[..]))
        .unwrap();
    assert_eq!(send(&st, open).await.0, StatusCode::NO_CONTENT);
    // Each mutating property write by Bob (a non-owner of object `ob`) → 403, even
    // though the verb's own write policy is now public.
    let mutating: &[(&str, &str, &[u8], &str)] = &[
        ("PUT", "code", b"\0asm\x01\0\0\0", "application/wasm"),
        ("PUT", "policy", br#"{"read":"public"}"#, "application/json"),
        ("PUT", "props", b"[]", "application/json"),
        ("DELETE", "code", b"", "application/json"),
    ];
    for (method, prop, body, ct) in mutating {
        let mut rb = Request::builder()
            .method(*method)
            .uri(format!("/v1/ob:v/{prop}"))
            .header(header::AUTHORIZATION, format!("Bearer {bob}"));
        if *method == "PUT" {
            rb = rb.header(header::CONTENT_TYPE, *ct);
        }
        let req = rb.body(Body::from(body.to_vec())).unwrap();
        assert_eq!(
            send(&st, req).await.0,
            StatusCode::FORBIDDEN,
            "object gate must block {method} :{prop} on a foreign object regardless of verb policy"
        );
    }
    // A READ is governed by the verb's read policy (public), NOT object ownership.
    assert_eq!(get_as(&st, "/v1/ob:v/meta", &bob).await.0, StatusCode::OK);
}

#[tokio::test]
async fn object_binding_autocreate_rejected_upload_leaves_no_object() {
    // SEC-3: auto-create happens only AFTER a successful deploy, so a rejected
    // (invalid) upload does not mint a permanent squatted object.
    let st = fresh_state_bound(crate::policy::ObjectBinding::AutoCreate);
    let (s, _) = upload(
        &st,
        "verb=ghost:do&kind=action",
        Some("application/wasm"),
        b"not a component",
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(
        get(&st, "/v1/ghost").await.0,
        StatusCode::NOT_FOUND,
        "rejected upload must not mint an object"
    );
    assert!(
        !get(&st, "/v1").await.1.contains("ghost"),
        "ghost object must not be listed"
    );
}

// ---- operator clean-reset (POST /admin/reset, ADR-0047) -------------------

#[tokio::test]
async fn admin_reset_off_by_default_404s_and_is_undiscovered() {
    // Deny-by-default: without RESTACT_ADMIN_RESET the endpoint (OPTIONS
    // included) is indistinguishable from no route, and discovery omits the token.
    let st = fresh_state();
    let (s, _) = post(&st, "/admin/reset", b"").await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let req = Request::builder()
        .method("OPTIONS")
        .uri("/admin/reset")
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&st, req).await.0, StatusCode::NOT_FOUND);
    let (_, disc) = get(&st, "/.well-known/restact").await;
    assert!(
        !disc.contains("admin-reset"),
        "discovery must omit the token when off: {disc}"
    );
}

#[tokio::test]
async fn admin_reset_public_wipes_objects_advertises_and_is_idempotent() {
    let st = with_reset_policy(fresh_state(), &["public"]);
    let (_, disc) = get(&st, "/.well-known/restact").await;
    assert!(
        disc.contains("admin-reset"),
        "configured reset must be advertised"
    );
    // Accumulate tenant state: an object on the data plane.
    assert!(send(&st, put_json("/v1/things/1", br#"{"name":"stray"}"#))
        .await
        .0
        .is_success());
    let (s, body) = get(&st, "/v1/things/1").await;
    assert_eq!(s, StatusCode::OK);
    assert!(body.contains("stray"));
    // Reset: open deployment (no auth configured) + `public` matcher → 200.
    let (s, body) = post(&st, "/admin/reset", b"").await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert!(body.contains("\"reset\":true"), "{body}");
    // The object is gone — data AND listing.
    assert_eq!(
        get(&st, "/v1/things/1").await.0,
        StatusCode::NOT_FOUND,
        "object data wiped"
    );
    assert!(
        !get(&st, "/v1").await.1.contains("things/1"),
        "object listing wiped"
    );
    // Discovery still answers and still advertises (post-bootstrap invariant).
    let (s, disc) = get(&st, "/.well-known/restact").await;
    assert_eq!(s, StatusCode::OK);
    assert!(disc.contains("admin-reset"));
    // A second reset over the already-clean host succeeds (idempotent).
    assert_eq!(post(&st, "/admin/reset", b"").await.0, StatusCode::OK);
}

#[tokio::test]
async fn admin_reset_auth_matrix_401_403_200() {
    // With auth configured: anonymous → 401 (M3, before the matcher), a token
    // matching no configured subject → 403, a matching role → 200.
    let store = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("build executor");
    let st = with_reset_policy(
        mk_state(
            Arc::new(exec),
            Some(TEST_SECRET.to_vec()),
            Default::default(),
        ),
        &["role:admin"],
    );
    let (s, _) = post(&st, "/admin/reset", b"").await;
    assert_eq!(
        s,
        StatusCode::UNAUTHORIZED,
        "anonymous may not reset once auth is configured"
    );
    let editor = mint(r#"{"sub":"ed","exp":9999999999,"roles":["editor"]}"#);
    let (s, _) = post_as(&st, "/admin/reset", &editor, b"").await;
    assert_eq!(
        s,
        StatusCode::FORBIDDEN,
        "non-matching principal is refused"
    );
    let admin = mint(r#"{"sub":"adm","exp":9999999999,"roles":["admin"]}"#);
    let (s, body) = post_as(&st, "/admin/reset", &admin, b"").await;
    assert_eq!(s, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn admin_reset_clears_registrations_through_their_own_store() {
    // The harness gives RegState a store DISTINCT from the executor's (as the
    // production process-isolation split could): the reset must clear the
    // registrations through RegState's own handle, not assume the executor's
    // wipe covered them.
    use crate::sync::RwLockExt;
    let st = with_reset_policy(fresh_state(), &["public"]);
    let rec = crate::store::RegistrationRecord {
        id: "sch-1".into(),
        kind: "schedule".into(),
        owner: "anonymous".into(),
        target: "demo:run".into(),
        interval_seconds: Some(60),
        topic: None,
        event: None,
        created_at_unix: 0,
        last_fired_unix: 0,
        grant: None,
    };
    st.regs.store.put_registration(&rec).unwrap();
    st.regs.live.write_safe().insert(rec.id.clone(), rec);
    let (s, _) = post(&st, "/admin/reset", b"").await;
    assert_eq!(s, StatusCode::OK);
    assert!(st.regs.live.read_safe().is_empty(), "live registry cleared");
    assert!(
        st.regs.store.registrations().unwrap().is_empty(),
        "registration records deleted"
    );
}

#[tokio::test]
async fn admin_reset_forgets_idempotency_replays() {
    // A cached Idempotency-Key result must not replay across a reset — the key
    // belongs to the pre-reset world.
    use crate::shared_state::IdemOutcome;
    let st = with_reset_policy(fresh_state(), &["public"]);
    // Seed a cached (Done) result through the SharedState seam; confirm it replays.
    st.shared
        .idem_commit("anon\0demo:run\0key1", b"old".to_vec());
    assert!(
        matches!(
            st.shared.idem_claim("anon\0demo:run\0key1"),
            IdemOutcome::Replay(_)
        ),
        "the seeded key should replay before the reset"
    );
    let (s, _) = post(&st, "/admin/reset", b"").await;
    assert_eq!(s, StatusCode::OK);
    // After reset the entry is gone, so a fresh claim succeeds (no replay).
    assert!(
        matches!(
            st.shared.idem_claim("anon\0demo:run\0key1"),
            IdemOutcome::Claimed
        ),
        "idempotency cache must start empty after reset"
    );
}

// ---- durable checkpoints (POST /admin/checkpoint + @host/checkpoint, ADR-0048)

/// Send a request and return ONLY the status — for SSE responses, whose body
/// is a long-lived stream that must not be drained to completion.
async fn status_only(state: &Arc<AppState>, req: Request<Body>) -> StatusCode {
    router(state).oneshot(req).await.unwrap().status()
}

#[tokio::test]
async fn admin_checkpoint_off_by_default_404s_and_is_undiscovered() {
    // Deny-by-default: without RESTACT_ADMIN_CHECKPOINT the endpoint (OPTIONS
    // included) is indistinguishable from no route; discovery omits the token.
    let st = fresh_state();
    let (s, _) = post(&st, "/admin/checkpoint", b"").await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let req = Request::builder()
        .method("OPTIONS")
        .uri("/admin/checkpoint")
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&st, req).await.0, StatusCode::NOT_FOUND);
    let (_, disc) = get(&st, "/.well-known/restact").await;
    assert!(
        !disc.contains("admin-checkpoint"),
        "discovery must omit the token when off: {disc}"
    );
}

#[tokio::test]
async fn admin_checkpoint_auth_matrix_and_snapshot_layout() {
    // With auth configured: anonymous → 401 (M3), a non-matching token → 403, a
    // wizard → 200 carrying the snapshot name. The snapshot directory holds the
    // store copy (FsStore layout: state/ + format.json) plus CHECKPOINT.json.
    let data = tempfile::tempdir().unwrap();
    let snaps = tempfile::tempdir().unwrap();
    let store = Arc::new(crate::store::FsStore::open(data.path()).unwrap());
    let exec = WasmtimeExecutor::new(store).expect("build executor");
    let st = with_checkpoint_policy(
        mk_state(
            Arc::new(exec),
            Some(TEST_SECRET.to_vec()),
            Default::default(),
        ),
        &["role:wizard"],
        snaps.path(),
    );
    // Discovery advertises the configured endpoint.
    let (_, disc) = get(&st, "/.well-known/restact").await;
    assert!(disc.contains("admin-checkpoint"), "{disc}");
    // Something durable to snapshot.
    let wiz = mint(r#"{"sub":"wiz","exp":9999999999,"roles":["wizard"]}"#);
    assert!(put_json_as(&st, "/v1/ck/probe", &wiz, br#"{"v":"before"}"#)
        .await
        .is_success());

    let (s, _) = post(&st, "/admin/checkpoint", b"").await;
    assert_eq!(
        s,
        StatusCode::UNAUTHORIZED,
        "anonymous may not checkpoint once auth is configured"
    );
    let player = mint(r#"{"sub":"pl","exp":9999999999,"roles":["player"]}"#);
    let (s, _) = post_as(&st, "/admin/checkpoint", &player, b"").await;
    assert_eq!(
        s,
        StatusCode::FORBIDDEN,
        "non-matching principal is refused"
    );
    let (s, body) = post_as(&st, "/admin/checkpoint", &wiz, b"").await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["checkpoint"], true, "{body}");
    assert!(v["durationMs"].is_u64(), "{body}");
    let snap = v["snapshot"].as_str().expect("snapshot name in response");
    assert!(snap.starts_with("checkpoint-"), "{snap}");

    // The snapshot is a valid FsStore root carrying the pre-checkpoint write.
    let dir = snaps.path().join(snap);
    assert!(dir.join("state").is_dir(), "state/ copied");
    assert!(dir.join("format.json").is_file(), "store stamp copied");
    assert!(
        dir.join("CHECKPOINT.json").is_file(),
        "checkpoint metadata stamped"
    );
    use crate::store::Store as _;
    let restored = crate::store::FsStore::open(&dir).unwrap();
    assert_eq!(
        restored
            .get_attrs("ck/probe")
            .unwrap()
            .get("v")
            .map(String::as_str),
        Some("before"),
        "snapshot holds the pre-checkpoint value"
    );
}

#[tokio::test]
async fn checkpoint_publishes_started_and_finished_on_host_topic() {
    // ADR-0048: the world OBSERVES durability — checkpoint-started then
    // checkpoint-finished{ok:true} on the unspoofable @host/checkpoint topic.
    let snaps = tempfile::tempdir().unwrap();
    let st = with_checkpoint_policy(fresh_state(), &["public"], snaps.path());
    let (replay_before, _rx) = st
        .event_bus
        .subscribe(crate::checkpoint::HOST_CHECKPOINT_TOPIC, 0);
    assert!(replay_before.is_empty());
    let (s, body) = post(&st, "/admin/checkpoint", b"").await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let (replay, _rx) = st
        .event_bus
        .subscribe(crate::checkpoint::HOST_CHECKPOINT_TOPIC, 0);
    let names: Vec<&str> = replay.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(
        names,
        vec!["checkpoint-started", "checkpoint-finished"],
        "{names:?}"
    );
    let fin: serde_json::Value = serde_json::from_str(&replay[1].data).unwrap();
    assert_eq!(fin["ok"], true, "{fin}");
    assert!(
        fin["snapshot"]
            .as_str()
            .unwrap_or("")
            .starts_with("checkpoint-"),
        "{fin}"
    );
}

#[tokio::test]
async fn host_topic_subscription_registers_and_fires() {
    // A verb subscription on @host/checkpoint is accepted (the consume-only
    // carve-out) and fires its target on checkpoint-finished — the
    // $checkpoint_finished hook. An addressable-path topic rule alone would
    // have refused the registration.
    let st = match js_auth_state() {
        Some(s) => s,
        None => return,
    };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let tick = r#"function invoke(i){ var n = Number(obj.get("count")||"0")+1; obj.set("count", String(n)); return String(n); }"#;
    let (s, b) = upload_src_as(
        &st,
        "verb=npc:onCheckpoint&kind=action&lang=text/javascript",
        &alice,
        "text/javascript",
        tick,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = post_as(
        &st,
        "/v1/subscriptions",
        &alice,
        br#"{"topic":"@host/checkpoint","target":"npc:onCheckpoint","event":"checkpoint-finished"}"#,
    )
    .await;
    assert_eq!(
        s,
        StatusCode::CREATED,
        "host topic must be subscribable: {b}"
    );
    // Fire: a checkpoint-finished event on the host topic reaches the target;
    // a different event name on the topic is filtered.
    let fin = crate::events::Event {
        seq: 1,
        topic: "@host/checkpoint".into(),
        name: "checkpoint-finished".into(),
        data: r#"{"ok":true}"#.into(),
        ..Default::default()
    };
    let started = crate::events::Event {
        name: "checkpoint-started".into(),
        seq: 2,
        ..fin.clone()
    };
    assert_eq!(
        crate::registrations::deliver_event(&st, &started).await,
        0,
        "event filter"
    );
    assert_eq!(
        crate::registrations::deliver_event(&st, &fin).await,
        1,
        "finished fires"
    );
    let (_, repr) = get_as(&st, "/v1/npc", &alice).await;
    assert!(
        repr.contains(r#""count":"1""#),
        "the subscription firing landed: {repr}"
    );
}

#[tokio::test]
async fn host_topic_sse_admits_authenticated_and_rejects_anonymous_under_auth() {
    // SSE on @host/checkpoint: consume-only carve-out. With auth configured an
    // anonymous subscriber is refused (401); a bearer principal gets the stream.
    // On an open (no-auth) deployment anonymous may listen.
    let store = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("build executor");
    let st = mk_state(
        Arc::new(exec),
        Some(TEST_SECRET.to_vec()),
        Default::default(),
    );
    let anon = Request::builder()
        .method("GET")
        .uri("/v1/@host/checkpoint")
        .header(header::ACCEPT, "text/event-stream")
        .body(Body::empty())
        .unwrap();
    assert_eq!(status_only(&st, anon).await, StatusCode::UNAUTHORIZED);
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let authed = Request::builder()
        .method("GET")
        .uri("/v1/@host/checkpoint")
        .header(header::ACCEPT, "text/event-stream")
        .header(header::AUTHORIZATION, format!("Bearer {alice}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(status_only(&st, authed).await, StatusCode::OK);
    // Open deployment: anonymous is admitted.
    let open = fresh_state();
    let anon2 = Request::builder()
        .method("GET")
        .uri("/v1/@host/checkpoint")
        .header(header::ACCEPT, "text/event-stream")
        .body(Body::empty())
        .unwrap();
    assert_eq!(status_only(&open, anon2).await, StatusCode::OK);
    // A non-host @-path is still rejected (no readable topic), so the carve-out
    // does not widen the reserved namespace beyond @host/.
    let shared = Request::builder()
        .method("GET")
        .uri("/v1/@shared/vault")
        .header(header::ACCEPT, "text/event-stream")
        .body(Body::empty())
        .unwrap();
    assert_eq!(status_only(&open, shared).await, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn repeated_checkpoints_get_distinct_names_and_prune_keeps_newest() {
    // The interval loop is a thin wrapper over run_checkpoint; what matters is
    // that back-to-back checkpoints (same unix second) still get DISTINCT
    // snapshot names (the AtomicU64 seq) — deterministic, no timer needed.
    let snaps = tempfile::tempdir().unwrap();
    let st = with_checkpoint_policy(fresh_state(), &["public"], snaps.path());
    let a = crate::checkpoint::run_checkpoint(&st, "interval")
        .await
        .unwrap();
    let b = crate::checkpoint::run_checkpoint(&st, "interval")
        .await
        .unwrap();
    assert_ne!(a.name, b.name, "same-second snapshots must not collide");
    assert!(snaps.path().join(&a.name).is_dir());
    assert!(snaps.path().join(&b.name).is_dir());
    // Both events fired twice on the host topic (started+finished per run).
    let (replay, _rx) = st
        .event_bus
        .subscribe(crate::checkpoint::HOST_CHECKPOINT_TOPIC, 0);
    assert_eq!(replay.len(), 4, "two started + two finished");
}

// ---- operations listing (GET /operations, ADR-0049) -----------------------

#[tokio::test]
async fn operations_listing_is_owner_scoped_and_oldest_first() {
    // ADR-0049: GET /operations lists the caller's OWN async operations,
    // oldest-first (insertion order), shaped {"operations":[…operation_json…]}.
    // Another tenant's operations never appear (the /operations/{id} rule).
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    deploy_demo_as(&st, "verb=demo:run", &alice, &demo).await;

    let (_, disc) = get(&st, "/.well-known/restact").await;
    assert!(
        disc.contains("operations-listing"),
        "always-on token advertised: {disc}"
    );

    let start_async = |token: String| {
        let st = st.clone();
        async move {
            let req = Request::builder()
                .method("POST")
                .uri("/v1/demo:run")
                .header("prefer", "respond-async")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::from(&b"echo hi"[..]))
                .unwrap();
            let (s, _, b) = send(&st, req).await;
            assert_eq!(s, StatusCode::ACCEPTED, "{}", String::from_utf8_lossy(&b));
            let v: serde_json::Value = serde_json::from_str(&String::from_utf8_lossy(&b)).unwrap();
            v["callId"].as_str().unwrap().to_string()
        }
    };
    let a1 = start_async(alice.clone()).await;
    let a2 = start_async(alice.clone()).await;
    let b1 = start_async(bob.clone()).await;

    let (s, body) = get_as(&st, "/operations", &alice).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    let ops = v["operations"].as_array().expect("operations array");
    let names: Vec<&str> = ops.iter().filter_map(|o| o["name"].as_str()).collect();
    assert_eq!(
        names,
        vec![format!("operations/{a1}"), format!("operations/{a2}")],
        "alice sees exactly her two ops, oldest first"
    );
    assert!(
        !body.contains(&b1),
        "bob's operation must not leak into alice's listing"
    );
    let (_, bob_body) = get_as(&st, "/operations", &bob).await;
    assert!(bob_body.contains(&b1), "bob sees his own: {bob_body}");
    assert!(!bob_body.contains(&a1), "…and none of alice's: {bob_body}");

    // Auth behavior mirrors /operations/{id}: a garbage bearer token is 401;
    // anonymous (no token) is a valid principal that simply owns nothing.
    let req = Request::builder()
        .method("GET")
        .uri("/operations")
        .header(header::AUTHORIZATION, "Bearer not-a-jwt")
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&st, req).await.0, StatusCode::UNAUTHORIZED);
    let (s, anon_body) = get(&st, "/operations").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        anon_body.replace(' ', ""),
        r#"{"operations":[]}"#,
        "{anon_body}"
    );
}

// =========================================================================
// Verb self-path — `object.path()` / `obj.path()` (ADR-0080, feature
// `object-self-path`)
// =========================================================================

/// The script under test in most of this section: report the bound object's own
/// path (or `null`) as a JSON document, so every assertion reads the exact value.
const WHERE_JS: &str = r#"function invoke(i){ return JSON.stringify({p: obj.path()}); }"#;

#[tokio::test]
async fn self_path_is_the_concrete_invoked_object_not_the_route_pattern() {
    // The load-bearing property: a verb deployed at a PATTERN route reads the
    // CONCRETE object it was invoked on. Without this, a `{id}` verb has no way to
    // learn which instance it is running against, which is why consumers resort to
    // stamping a stored copy of the address at creation time.
    let st = match js_state() {
        Some(s) => s,
        None => return,
    };
    let (s, b) = upload_src(
        &st,
        "verb=sp/{id}:where&kind=function&lang=text/javascript",
        "text/javascript",
        WHERE_JS,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = get(&st, "/v1/sp/a1:where").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b, r#"{"p":"sp/a1"}"#, "concrete instance, not the pattern");
    // A second instance of the SAME deployed verb reads its own path — the value is
    // a property of the invocation, not of the deployment.
    let (_, b) = get(&st, "/v1/sp/b2:where").await;
    assert_eq!(b, r#"{"p":"sp/b2"}"#);
    assert!(!b.contains("{id}"), "the pattern must never surface: {b}");

    // A multi-segment pattern resolves the whole concrete path, not just the tail.
    let (s, b) = upload_src(
        &st,
        "verb=ws/{id}/pages/{id}:deep&kind=function&lang=text/javascript",
        "text/javascript",
        WHERE_JS,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (_, b) = get(&st, "/v1/ws/w1/pages/p3:deep").await;
    assert_eq!(b, r#"{"p":"ws/w1/pages/p3"}"#);

    // A `function` may call it: it is a pure read of the invocation, granting no
    // authority the caller lacks (the caller named this path in the URL to get here).
    // Every assertion above went through a `kind=function` verb over `GET`.
}

#[tokio::test]
async fn self_path_is_none_when_there_is_no_bound_object() {
    let st = match js_state() {
        Some(s) => s,
        None => return,
    };
    // An UNBOUND verb (service-root form `:name`) has no object — `null`, not the
    // empty string a guest would otherwise have to special-case.
    let (s, b) = upload_src(
        &st,
        "verb=:rootless&kind=function&lang=text/javascript",
        "text/javascript",
        WHERE_JS,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = get(&st, "/v1/:rootless").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b, r#"{"p":null}"#, "unbound verb has no bound object");

    // Deny-by-default on the `object` grant, exactly as `shape`/`get-bytes`: a verb
    // deployed `?object=deny` reads `null` rather than erroring, because a denied
    // read is indistinguishable from an absent one throughout this interface.
    let (s, b) = upload_src(
        &st,
        "verb=sp/{id}:nogrant&kind=function&lang=text/javascript&object=deny",
        "text/javascript",
        WHERE_JS,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = get(&st, "/v1/sp/a1:nogrant").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b, r#"{"p":null}"#, "no object grant -> no self path");

    // POSITIVE CONTROL: both assertions above are satisfied by a `path()` that
    // always returns `none`, so pin that the SAME script at a BOUND route with the
    // grant intact does return a path. Without this the test is vacuous.
    let (s, b) = upload_src(
        &st,
        "verb=sp/{id}:granted&kind=function&lang=text/javascript",
        "text/javascript",
        WHERE_JS,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (_, b) = get(&st, "/v1/sp/a1:granted").await;
    assert_eq!(b, r#"{"p":"sp/a1"}"#, "control: bound + granted -> a path");
}

#[tokio::test]
async fn self_path_is_a_usable_address_for_get_at_and_query() {
    // The point of the primitive: the returned string is a real address the verb can
    // feed straight back into the rest of the capability. This is what lets a
    // consumer retire a stored self-reference.
    let st = match js_state() {
        Some(s) => s,
        None => return,
    };
    let src = r#"function invoke(i){
        var me = obj.path();
        var kids = obj.query({prefix: me + "/", limit: 50});
        return JSON.stringify({me: me,
                               mine: obj.getAt(me, "title"),
                               kids: kids.objects.map(function(o){ return o.path; })});
    }"#;
    let (s, b) = upload_src(
        &st,
        "verb=note/{id}:self&kind=function&lang=text/javascript",
        "text/javascript",
        src,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    for (uri, body) in [
        ("/v1/note/n1", r#"{"title":"hello"}"#),
        ("/v1/note/n1/blocks/b1", r#"{"text":"one"}"#),
        ("/v1/note/n1/blocks/b2", r#"{"text":"two"}"#),
    ] {
        let req = Request::builder()
            .method("PUT")
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.as_bytes().to_vec()))
            .unwrap();
        assert_eq!(send(&st, req).await.0, StatusCode::NO_CONTENT);
    }
    let (s, b) = get(&st, "/v1/note/n1:self").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b.contains(r#""me":"note/n1""#), "{b}");
    assert!(
        b.contains(r#""mine":"hello""#),
        "self path round-trips through get-at: {b}"
    );
    assert!(
        b.contains("note/n1/blocks/b1") && b.contains("note/n1/blocks/b2"),
        "self path scopes a subtree query: {b}"
    );
}

#[tokio::test]
async fn self_path_is_per_frame_under_composition() {
    // Each frame carries its own `HostState`, so a composed-into verb sees ITS OWN
    // bound object, not the root frame's. A verb can therefore be composed from
    // anywhere and still address itself correctly.
    let st = match js_state() {
        Some(s) => s,
        None => return,
    };
    let (s, b) = upload_src(
        &st,
        "verb=inner/{id}:report&kind=function&lang=text/javascript",
        "text/javascript",
        WHERE_JS,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let outer = r#"function invoke(i){
        return JSON.stringify({outer: obj.path(), inner: JSON.parse(compose("inner/i9:report","")).p});
    }"#;
    let (s, b) = upload_src(
        &st,
        "verb=outer/{id}:both&kind=function&lang=text/javascript&calls=inner/i9:report",
        "text/javascript",
        outer,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = get(&st, "/v1/outer/o7:both").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(
        b, r#"{"outer":"outer/o7","inner":"inner/i9"}"#,
        "each frame reports its own bound object"
    );
}

#[tokio::test]
async fn self_path_is_unchanged_by_runs_as_owner() {
    // ADR-0044 switches the PRINCIPAL, not the object. The self path is not
    // principal-derived, so a setuid verb still reads the concrete object it was
    // invoked on — and it reads the same value for two different callers.
    let st = match js_auth_state() {
        Some(s) => s,
        None => return,
    };
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    let src = r#"function invoke(i){ return JSON.stringify({p: obj.path(), as: caller.subject()}); }"#;
    let (s, b) = upload_src_as(
        &st,
        "verb=rao/{id}:where&kind=function&lang=text/javascript&runs_as=owner&exec=public",
        &alice,
        "text/javascript",
        src,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = get_as(&st, "/v1/rao/x1:where", &bob).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(
        b, r#"{"p":"rao/x1","as":"alice"}"#,
        "runs-as-owner rewrites the principal; the bound object is untouched"
    );
    let (_, b) = get_as(&st, "/v1/rao/x2:where", &alice).await;
    assert_eq!(b, r#"{"p":"rao/x2","as":"alice"}"#);
}

#[tokio::test]
async fn self_path_under_accessor_dispatch_and_a_lifecycle_hook() {
    // Two invocation paths a caller never names a verb on. Both build a CONCRETE
    // route, so both see a concrete self path.
    let st = match js_state() {
        Some(s) => s,
        None => return,
    };
    // (a) Accessor dispatch (ADR-0031/0037): `GET /v1/acc/x1` resolves to `acc/x1:get`.
    let (s, b) = upload_src(
        &st,
        "verb=acc/{id}:get&kind=function&lang=text/javascript",
        "text/javascript",
        WHERE_JS,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = get(&st, "/v1/acc/x1").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(
        b, r#"{"p":"acc/x1"}"#,
        "an accessor sees the object it was dispatched for"
    );

    // (b) A lifecycle hook (ADR-0035/0039) fires on the MUTATED object, so its self
    // path is that object — not the hook's registration pattern. The hook is
    // best-effort and its output is discarded, so it records the value by writing it
    // to a witness object.
    let hook = r#"function invoke(i){ obj.setAt("hookwitness", "saw", obj.path()); return "ok"; }"#;
    let (s, b) = upload_src(
        &st,
        "verb=hk/{id}:onCreate&kind=action&lang=text/javascript",
        "text/javascript",
        hook,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let req = Request::builder()
        .method("PUT")
        .uri("/v1/hk/z1")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(&br#"{"v":"1"}"#[..]))
        .unwrap();
    assert_eq!(send(&st, req).await.0, StatusCode::NO_CONTENT);
    let (s, b) = get(&st, "/v1/hookwitness").await;
    assert_eq!(s, StatusCode::OK, "the hook must have fired: {b}");
    assert!(
        b.contains(r#""saw":"hk/z1""#),
        "hook self path is the mutated object: {b}"
    );
}

// =========================================================================
// The mediated secrets mount, over real HTTP (ADR-0087 D4-D8, tranche c)
// =========================================================================

const MOUNT_PATTERN: &str = "ws/{ws}/secrets/{name}";
const MOUNT_PATH: &str = "ws/w1/secrets/stripe-key";
const SENTINEL: &str = "sk_live_PLANTED_SENTINEL_never_persisted_or_returned";

/// A minimal in-memory `SecretsBackend` for HTTP-level tests. Duplicated (not
/// shared) from `wasm_exec::data::tests::MockBackend` — the two are sibling
/// private test modules with no common exposed seam, and it is a handful of
/// lines; see that module for the same shape at the engine level.
struct TestSecretsBackend {
    versions: std::sync::Mutex<std::collections::HashMap<String, (u64, u64)>>,
    fail: std::sync::atomic::AtomicBool,
}
impl TestSecretsBackend {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            versions: std::sync::Mutex::new(std::collections::HashMap::new()),
            fail: std::sync::atomic::AtomicBool::new(false),
        })
    }
    fn set_fail(&self, fail: bool) {
        self.fail.store(fail, std::sync::atomic::Ordering::SeqCst);
    }
}
impl crate::secrets::SecretsBackend for TestSecretsBackend {
    fn put(&self, key: &str, _value: &[u8]) -> std::io::Result<crate::secrets::SecretMeta> {
        if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(std::io::Error::other("mock backend failure"));
        }
        let mut v = self.versions.lock().unwrap();
        let created_at_unix = v.get(key).map(|&(_, c)| c).unwrap_or(1_700_000_000);
        let version = v.get(key).map(|&(ver, _)| ver + 1).unwrap_or(1);
        v.insert(key.to_string(), (version, created_at_unix));
        Ok(crate::secrets::SecretMeta { version, created_at_unix, updated_at_unix: created_at_unix + version - 1 })
    }
    fn meta(&self, key: &str) -> std::io::Result<Option<crate::secrets::SecretMeta>> {
        Ok(self.versions.lock().unwrap().get(key).map(|&(version, created_at_unix)| {
            crate::secrets::SecretMeta { version, created_at_unix, updated_at_unix: created_at_unix + version - 1 }
        }))
    }
    fn delete(&self, key: &str) -> std::io::Result<()> {
        if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(std::io::Error::other("mock backend failure"));
        }
        self.versions.lock().unwrap().remove(key);
        Ok(())
    }
    fn resolve(&self, _key: &str) -> std::io::Result<Option<zeroize::Zeroizing<Vec<u8>>>> {
        Ok(None)
    }
    fn ping(&self) -> std::io::Result<()> {
        Ok(())
    }
    fn label(&self) -> &'static str {
        "mock (http_tests)"
    }
}

/// An HS256-auth state with the secrets mount configured — the executor test
/// seam (`set_secrets_mount_pattern`/`set_secrets_backend`, no process-global
/// env, which would race parallel tests) plus the matching `AppState` mirror
/// (production sets both from the SAME env pair at boot), mirroring
/// `auth_state_governed`'s established pattern.
fn secrets_state() -> (Arc<AppState>, Arc<TestSecretsBackend>) {
    let store = Arc::new(MemStore::new());
    let mut exec = WasmtimeExecutor::new(store).expect("exec");
    exec.set_secrets_mount_pattern(Some(MOUNT_PATTERN.to_string()));
    let backend = TestSecretsBackend::new();
    exec.set_secrets_backend(backend.clone());
    let mut st = mk_state(Arc::new(exec), Some(TEST_SECRET.to_vec()), Default::default());
    Arc::get_mut(&mut st).expect("sole owner").secrets_mount = Some(MOUNT_PATTERN.to_string());
    (st, backend)
}

/// D7: the `secrets-management` token is advertised iff a mount is configured.
#[tokio::test]
async fn secrets_management_token_gated_by_mount() {
    let off = auth_state();
    let (_, disc_off) = get(&off, "/.well-known/restact").await;
    assert!(!disc_off.contains("secrets-management"), "token absent with no mount configured: {disc_off}");

    let (on, _backend) = secrets_state();
    let (_, disc_on) = get(&on, "/.well-known/restact").await;
    assert!(disc_on.contains("secrets-management"), "token advertised once a mount is in service: {disc_on}");
}

/// R1/D1/D5: the value-absence proof — a mediated create's HTTP response body,
/// the reference's own GET representation, and the raw stored attrs never
/// contain the planted sentinel value anywhere, byte-grepped, not just by key
/// name.
#[tokio::test]
async fn secret_mount_put_never_returns_or_persists_the_value() {
    let (st, _backend) = secrets_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let body = serde_json::json!({"value": SENTINEL}).to_string();
    let req = Request::builder()
        .method("PUT")
        .uri(format!("/v1/{MOUNT_PATH}"))
        .header(header::AUTHORIZATION, format!("Bearer {alice}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.into_bytes()))
        .unwrap();
    let (status, _headers, put_body) = send(&st, req).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(
        !put_body.windows(SENTINEL.len()).any(|w| w == SENTINEL.as_bytes()),
        "the PUT response body must never carry the value"
    );

    let (get_status, get_body) = get_as(&st, &format!("/v1/{MOUNT_PATH}"), &alice).await;
    assert_eq!(get_status, StatusCode::OK);
    assert!(!get_body.contains(SENTINEL), "GET metadata must never carry the value: {get_body}");
    assert!(!get_body.contains("\"value\""), "the representation must never carry a 'value' member: {get_body}");
    // The founding system fields + the mediation-owned `version` member ARE
    // part of the representation (D5's "for free" metadata).
    assert!(get_body.contains("\"version\":\"1\""), "{get_body}");
    assert!(get_body.contains("\"$create_time\""), "{get_body}");
    assert!(get_body.contains("\"$update_time\""), "{get_body}");

    // The FULL representation is exactly the three metadata members — not
    // merely "no key named 'value'", but no unexpected key at all.
    let repr: serde_json::Value = serde_json::from_str(&get_body).unwrap();
    let mut keys: Vec<&str> = repr.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort();
    assert_eq!(keys, vec!["$create_time", "$update_time", "version"], "{get_body}");

    // The strongest form of the proof lives at the engine level
    // (`wasm_exec::data::tests::secret_mount_put_never_persists_the_value`),
    // which byte-greps the RAW stored attrs directly (no ACL filter in the
    // way) — `AppState::store` here is a separate bookkeeping handle
    // (`/readyz`/checkpoint), not the executor's own object store, so it
    // cannot repeat that proof from this side.
}

/// R1: `version` is mediation-owned — a data-plane PUT naming it (without
/// `value`) is refused outright, on a mount path only.
#[tokio::test]
async fn secret_mount_put_version_without_value_is_refused() {
    let (st, _backend) = secrets_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let status = put_json_as(&st, &format!("/v1/{MOUNT_PATH}"), &alice, br#"{"version":"99"}"#).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // Off a mount path, `version` remains an ordinary undeclared property name.
    let status2 = put_json_as(&st, "/v1/ws/w1/pages/p1", &alice, br#"{"version":"99"}"#).await;
    assert_eq!(status2, StatusCode::NO_CONTENT, "off-mount: 'version' is unaffected");
}

/// R2/D6.3: `$`-prefixed members may never accompany `value` on the same PUT —
/// refused outright, not silently stripped.
#[tokio::test]
async fn secret_mount_put_dollar_member_alongside_value_is_refused() {
    let (st, _backend) = secrets_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let body = serde_json::json!({"value": "x", "$policy": {"read": ["public"]}}).to_string();
    let status = put_json_as(&st, &format!("/v1/{MOUNT_PATH}"), &alice, body.as_bytes()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // Nothing was created by the refused attempt.
    assert_eq!(get_as(&st, &format!("/v1/{MOUNT_PATH}"), &alice).await.0, StatusCode::NOT_FOUND);
}

/// R1: a non-JSON (blob) PUT on a mount path is refused.
#[tokio::test]
async fn secret_mount_put_blob_is_refused() {
    let (st, _backend) = secrets_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let req = Request::builder()
        .method("PUT")
        .uri(format!("/v1/{MOUNT_PATH}"))
        .header(header::AUTHORIZATION, format!("Bearer {alice}"))
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .body(Body::from(SENTINEL.as_bytes().to_vec()))
        .unwrap();
    let (status, _, body) = send(&st, req).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        !body.windows(SENTINEL.len()).any(|w| w == SENTINEL.as_bytes()),
        "a refused blob PUT must never echo the body back"
    );
}

/// R1 (load-bearing): a non-value PUT on a mount path remains an ORDINARY
/// object write of non-reserved members — the grant flow's `$policy` PUT (a
/// SEPARATE request from the value-bearing create) keeps working unchanged.
#[tokio::test]
async fn secret_mount_grant_flow_policy_put_after_creation_keeps_working() {
    let (st, _backend) = secrets_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    let body = serde_json::json!({"value": "sk_live_x"}).to_string();
    assert_eq!(put_json_as(&st, &format!("/v1/{MOUNT_PATH}"), &alice, body.as_bytes()).await, StatusCode::NO_CONTENT);
    // bob cannot read yet (born owner-only).
    assert_eq!(get_as(&st, &format!("/v1/{MOUNT_PATH}"), &bob).await.0, StatusCode::NOT_FOUND);
    // alice grants bob read (a manage act on the reference's OWN write policy —
    // the ordinary $policy channel, untouched by the mediation since this PUT
    // carries no `value`).
    let grant = serde_json::json!({"$policy": {"read": ["owner", "sub:bob"], "write": ["owner"], "delete": ["owner"]}}).to_string();
    assert_eq!(
        put_json_as(&st, &format!("/v1/{MOUNT_PATH}"), &alice, grant.as_bytes()).await,
        StatusCode::NO_CONTENT
    );
    let (status, body) = get_as(&st, &format!("/v1/{MOUNT_PATH}"), &bob).await;
    assert_eq!(status, StatusCode::OK, "bob can now read the metadata: {body}");
    assert!(!body.contains("value"), "still metadata only: {body}");
}

// ---- Secret slots are born owner-only, whatever the creating write carries ----
//
// Defect: a value-less `PUT ws/<id>/secrets/<name> {}` is an ORDINARY object
// write (R1), which sets `$owner` and NO `$policy`; the slot then inherits the
// workspace anchor's grant (editors read+write), and the first `value` write is
// classed a rotate (`$owner` present) so the born-owner-only stamp never lands.
// Spec: "A reference created this way MUST be born with an explicit owner-only
// `$policy` established in its creating write, so it is never world-readable
// for an instant" (draft-byrd-restact-protocol-00.md, secrets-management).

/// A mount + inheritance state, with `ws/w1` an inherited anchor whose grant
/// admits `bob` as an EDITOR (read+write, never delete) — the workspace shape
/// a stackumi editor gets. Alice owns the anchor and everything she creates.
async fn secrets_editor_state() -> (Arc<AppState>, Arc<TestSecretsBackend>, String, String) {
    let store = Arc::new(MemStore::new());
    let mut exec = WasmtimeExecutor::new(store).expect("exec");
    exec.set_secrets_mount_pattern(Some(MOUNT_PATTERN.to_string()));
    exec.set_policy_inheritance(true);
    let backend = TestSecretsBackend::new();
    exec.set_secrets_backend(backend.clone());
    let mut st = mk_state(Arc::new(exec), Some(TEST_SECRET.to_vec()), Default::default());
    {
        let m = Arc::get_mut(&mut st).expect("sole owner");
        m.secrets_mount = Some(MOUNT_PATTERN.to_string());
        m.policy_inheritance = true;
    }
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    let anchor = br#"{"$policy":{"inherit":true,"read":["owner","sub:bob"],"write":["owner","sub:bob"],"delete":["owner"]}}"#;
    assert_eq!(put_json_as(&st, "/v1/ws/w1", &alice, anchor).await, StatusCode::NO_CONTENT);
    (st, backend, alice, bob)
}

/// The editor sees nothing of the slot: 404 on read, 403 on a `value` write
/// (and the refused write never reaches the backend), absent from the listing.
async fn assert_slot_owner_only_for_editor(
    st: &Arc<AppState>,
    backend: &TestSecretsBackend,
    bob: &str,
    what: &str,
) {
    let uri = format!("/v1/{MOUNT_PATH}");
    let (rs, rb) = get_as(st, &uri, bob).await;
    assert_eq!(rs, StatusCode::NOT_FOUND, "{what}: an ungranted editor must not read the slot: {rb}");
    let before = backend.versions.lock().unwrap().get(MOUNT_PATH).copied();
    let ws = put_json_as(st, &uri, bob, br#"{"value":"sk_editor_substitution"}"#).await;
    assert_eq!(ws, StatusCode::FORBIDDEN, "{what}: an ungranted editor must not write the slot's value");
    assert_eq!(
        backend.versions.lock().unwrap().get(MOUNT_PATH).copied(),
        before,
        "{what}: a refused write must never reach the backend"
    );
    let (ls, lb) = get_as(st, "/v1", bob).await;
    assert_eq!(ls, StatusCode::OK, "{lb}");
    assert!(!lb.contains(MOUNT_PATH), "{what}: the slot must be absent from the editor's listing: {lb}");
}

/// `PUT {}` alone: the slot is owner-only BEFORE any value exists.
#[tokio::test]
async fn secret_slot_valueless_put_is_born_owner_only() {
    let (st, backend, alice, bob) = secrets_editor_state().await;
    let uri = format!("/v1/{MOUNT_PATH}");
    assert_eq!(put_json_as(&st, &uri, &alice, b"{}").await, StatusCode::NO_CONTENT);
    assert_slot_owner_only_for_editor(&st, &backend, &bob, "value-less create").await;
    assert_eq!(get_as(&st, &uri, &alice).await.0, StatusCode::OK, "the owner still reads her own slot");
}

/// `PUT {}` then `PUT {value}`: still owner-only after the value lands.
#[tokio::test]
async fn secret_slot_valueless_put_then_value_stays_owner_only() {
    let (st, backend, alice, bob) = secrets_editor_state().await;
    let uri = format!("/v1/{MOUNT_PATH}");
    assert_eq!(put_json_as(&st, &uri, &alice, b"{}").await, StatusCode::NO_CONTENT);
    assert_eq!(put_json_as(&st, &uri, &alice, br#"{"value":"sk_live_x"}"#).await, StatusCode::NO_CONTENT);
    assert_slot_owner_only_for_editor(&st, &backend, &bob, "create-then-fill").await;
    let (s, b) = get_as(&st, &uri, &alice).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b.contains("\"version\":\"1\""), "the owner's fill is the first version: {b}");
}

/// The credential-substitution case, stated directly: an editor's `PUT {value}`
/// on an owner's EMPTY slot is refused, and the owner's later value stands.
#[tokio::test]
async fn secret_slot_editor_cannot_substitute_value_into_owners_empty_slot() {
    let (st, backend, alice, bob) = secrets_editor_state().await;
    let uri = format!("/v1/{MOUNT_PATH}");
    assert_eq!(put_json_as(&st, &uri, &alice, b"{}").await, StatusCode::NO_CONTENT);
    let status = put_json_as(&st, &uri, &bob, br#"{"value":"sk_attacker_chosen"}"#).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "editor substitution into an empty slot must be refused");
    assert!(
        !backend.versions.lock().unwrap().contains_key(MOUNT_PATH),
        "the refused substitution must never have reached the backend"
    );
    assert_eq!(put_json_as(&st, &uri, &alice, br#"{"value":"sk_owner"}"#).await, StatusCode::NO_CONTENT);
    let (_, b) = get_as(&st, &uri, &alice).await;
    assert!(b.contains("\"version\":\"1\""), "only the owner's write ever reached the backend: {b}");
}

/// A value-less create carrying OTHER (non-`$`) members is born owner-only too.
#[tokio::test]
async fn secret_slot_create_with_other_members_is_born_owner_only() {
    let (st, backend, alice, bob) = secrets_editor_state().await;
    let uri = format!("/v1/{MOUNT_PATH}");
    assert_eq!(put_json_as(&st, &uri, &alice, br#"{"notes":"prod key"}"#).await, StatusCode::NO_CONTENT);
    assert_slot_owner_only_for_editor(&st, &backend, &bob, "create with notes").await;
}

/// One-shot `PUT {value}`: unchanged, owner-only (regression guard — passes
/// today by design; it must keep passing).
#[tokio::test]
async fn secret_slot_one_shot_value_put_stays_owner_only() {
    let (st, backend, alice, bob) = secrets_editor_state().await;
    let uri = format!("/v1/{MOUNT_PATH}");
    assert_eq!(put_json_as(&st, &uri, &alice, br#"{"value":"sk_live_x"}"#).await, StatusCode::NO_CONTENT);
    assert_slot_owner_only_for_editor(&st, &backend, &bob, "one-shot create").await;
}

/// A creating write carrying its OWN `$policy` keeps it: the explicit policy
/// stands, the host does not overwrite it with the birth policy. (Today's
/// behaviour; the fix must preserve it.)
#[tokio::test]
async fn secret_slot_creating_write_with_explicit_policy_keeps_it() {
    let (st, _backend, alice, bob) = secrets_editor_state().await;
    let uri = format!("/v1/{MOUNT_PATH}");
    let explicit = br#"{"$policy":{"read":["owner","sub:bob"],"write":["owner"],"delete":["owner"]}}"#;
    assert_eq!(put_json_as(&st, &uri, &alice, explicit).await, StatusCode::NO_CONTENT);
    let (s, b) = get_as(&st, &uri, &bob).await;
    assert_eq!(s, StatusCode::OK, "the explicit policy grants bob read and must stand: {b}");
    assert_eq!(
        put_json_as(&st, &uri, &bob, br#"{"value":"sk_x"}"#).await,
        StatusCode::FORBIDDEN,
        "the explicit policy withholds write from bob"
    );
}

/// An explicit `$policy` alongside other members in a creating value-less PUT
/// also stands (the exception is "carries its own `$policy`", not "`$policy` only").
#[tokio::test]
async fn secret_slot_creating_write_with_explicit_policy_and_other_members_keeps_it() {
    let (st, _backend, alice, bob) = secrets_editor_state().await;
    let uri = format!("/v1/{MOUNT_PATH}");
    let body = br#"{"notes":"shared","$policy":{"read":["owner","sub:bob"],"write":["owner"],"delete":["owner"]}}"#;
    assert_eq!(put_json_as(&st, &uri, &alice, body).await, StatusCode::NO_CONTENT);
    let (s, b) = get_as(&st, &uri, &bob).await;
    assert_eq!(s, StatusCode::OK, "the explicit policy grants bob read and must stand: {b}");
}

// ---- Fix round 1: the reviewer's probes, kept as pins (F1/F2, M6/M8) ----

/// Build the editor state (inherit anchor ws/w1: alice owns, bob read+write) with
/// native verbs registered, optionally in atomic-invocation mode.
async fn secret_slot_probe_state(atomic: bool) -> (Arc<AppState>, Arc<TestSecretsBackend>, String, String) {
    let (st, b, a, bb, _store) = secret_slot_probe_state_s(atomic).await;
    (st, b, a, bb)
}
async fn secret_slot_probe_state_s(atomic: bool) -> (Arc<AppState>, Arc<TestSecretsBackend>, String, String, Arc<MemStore>) {
    let store = Arc::new(MemStore::new());
    let keep = store.clone();
    let mut exec = WasmtimeExecutor::new(store).expect("exec");
    exec.set_secrets_mount_pattern(Some(MOUNT_PATTERN.to_string()));
    exec.set_policy_inheritance(true);
    exec.set_atomic_invocation(atomic);
    let backend = TestSecretsBackend::new();
    exec.set_secrets_backend(backend.clone());
    // A verb bound ON the mount that writes ordinary instance data (bound object.set).
    let touch: crate::wasm_exec::NativeHandler = std::sync::Arc::new(|ctx: &mut crate::wasm_exec::NativeCtx| {
        ctx.set("notes", "touched")?;
        Ok(b"ok".to_vec())
    });
    let mut spec = crate::wasm_exec::NativeVerbSpec::new(
        crate::wasm_exec::VerbKind::Action,
        crate::policy::Policy::default_for("alice"),
    );
    spec.granted_data = true;
    exec.register_native_verb("ws/{ws}/secrets/{name}:touch", spec, touch);
    // A verb elsewhere that does a FOREIGN set-at onto the mount path.
    let plant: crate::wasm_exec::NativeHandler = std::sync::Arc::new(|ctx: &mut crate::wasm_exec::NativeCtx| {
        ctx.set_at("ws/w1/secrets/stripe-key", "notes", "planted")?;
        Ok(b"ok".to_vec())
    });
    let mut spec2 = crate::wasm_exec::NativeVerbSpec::new(
        crate::wasm_exec::VerbKind::Action,
        crate::policy::Policy::default_for("alice"),
    );
    spec2.granted_data = true;
    exec.register_native_verb("ws/{ws}/pages/{id}:plant", spec2, plant);
    let mut st = mk_state(Arc::new(exec), Some(TEST_SECRET.to_vec()), Default::default());
    {
        let m = Arc::get_mut(&mut st).expect("sole owner");
        m.secrets_mount = Some(MOUNT_PATTERN.to_string());
        m.policy_inheritance = true;
    }
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    let anchor = br#"{"$policy":{"inherit":true,"read":["owner","sub:bob"],"write":["owner","sub:bob"],"delete":["owner"]}}"#;
    assert_eq!(put_json_as(&st, "/v1/ws/w1", &alice, anchor).await, StatusCode::NO_CONTENT);
    (st, backend, alice, bob, keep)
}

/// PROBE A (conditional mode): a bound `object.set` from a verb bound on the mount
/// creates the slot. Desired: born owner-only (bob 404).
#[tokio::test]
async fn secret_slot_probe_a_bound_object_set_create_is_born_owner_only() {
    let (st, _b, _alice, bob) = secret_slot_probe_state(false).await;
    let r = st.exec.invoke("ws/w1/secrets/stripe-key:touch", Some(crate::wasm_exec::VerbKind::Action), &subj("alice"), Vec::new());
    assert!(r.is_err(), "a bound set creating a mount object must error at the call: {r:?}");
    let (s, b) = get_as(&st, &format!("/v1/{MOUNT_PATH}"), &bob).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "bound object.set create must be born owner-only: {b}");
}

/// PROBE A2 (conditional mode): the chain — bound set leaves an OWNERLESS slot; an
/// editor's value-less PUT then claims `$owner` WITHOUT a stamp (write_object_props_pre's
/// was_created is fresh.is_empty()); the anchor owner then fills it.
#[tokio::test]
async fn secret_slot_probe_a2_ownerless_slot_claimed_by_editor_then_filled() {
    let (st, backend, alice, bob) = secret_slot_probe_state(false).await;
    // The bound set can no longer leave an ownerless slot behind (F1)...
    st.exec.invoke("ws/w1/secrets/stripe-key:touch", Some(crate::wasm_exec::VerbKind::Action), &subj("alice"), Vec::new()).unwrap_err();
    let uri = format!("/v1/{MOUNT_PATH}");
    // ...so an editor's claim is a governed CREATE and is refused (F2).
    assert_eq!(put_json_as(&st, &uri, &bob, br#"{"notes":"mine"}"#).await, StatusCode::FORBIDDEN);
    assert_eq!(put_json_as(&st, &uri, &alice, br#"{"value":"sk_alice"}"#).await, StatusCode::NO_CONTENT);
    assert_eq!(get_as(&st, &uri, &alice).await.0, StatusCode::OK, "the real owner keeps her slot");
    assert_eq!(get_as(&st, &uri, &bob).await.0, StatusCode::NOT_FOUND);
    let sub = put_json_as(&st, &uri, &bob, br#"{"value":"sk_bob_substituted"}"#).await;
    assert_eq!(sub, StatusCode::FORBIDDEN, "an editor must never be able to substitute the owner's value");
    assert!(backend.versions.lock().unwrap().contains_key(MOUNT_PATH));
}

/// PROBE B (atomic-invocation mode): bob's verb plants the slot via a buffered
/// foreign set-at; alice then fills it.
#[tokio::test]
async fn secret_slot_probe_b_atomic_foreign_set_at_plant() {
    let (st, _backend, alice, bob) = secret_slot_probe_state(true).await;
    let r = st.exec.invoke("ws/w1/pages/p1:plant", Some(crate::wasm_exec::VerbKind::Action), &subj("bob"), Vec::new());
    assert!(r.is_err(), "a buffered foreign set-at creating a mount object must error at the call: {r:?}");
    let uri = format!("/v1/{MOUNT_PATH}");
    assert_eq!(get_as(&st, &uri, &alice).await.0, StatusCode::NOT_FOUND, "nothing was planted");
    assert_eq!(put_json_as(&st, &uri, &alice, br#"{"value":"sk_alice"}"#).await, StatusCode::NO_CONTENT);
    assert_eq!(get_as(&st, &uri, &alice).await.0, StatusCode::OK);
    assert_eq!(get_as(&st, &uri, &bob).await.0, StatusCode::NOT_FOUND);
    let sub = put_json_as(&st, &uri, &bob, br#"{"value":"sk_bob_substituted"}"#).await;
    assert_eq!(sub, StatusCode::FORBIDDEN, "an editor must never be able to substitute the owner's value");
}

/// PROBE B-control (conditional mode): the same plant via a SYNCHRONOUS set-at is refused.
#[tokio::test]
async fn secret_slot_probe_b_control_conditional_foreign_set_at_plant_refused() {
    let (st, _backend, _alice, _bob) = secret_slot_probe_state(false).await;
    let r = st.exec.invoke("ws/w1/pages/p1:plant", Some(crate::wasm_exec::VerbKind::Action), &subj("bob"), Vec::new());
    assert!(r.is_err(), "sync set-at plant by an editor must be refused");
}

/// PROBE C: an editor's VALUE-LESS create under a governed anchor is refused (the
/// implementer's claim) and leaves nothing behind.
#[tokio::test]
async fn secret_slot_probe_c_editor_valueless_create_refused() {
    let (st, _backend, _alice, bob) = secret_slot_probe_state(false).await;
    let uri = format!("/v1/{MOUNT_PATH}");
    assert_eq!(put_json_as(&st, &uri, &bob, b"{}").await, StatusCode::FORBIDDEN);
    assert_eq!(put_json_as(&st, &uri, &bob, br#"{"notes":"x"}"#).await, StatusCode::FORBIDDEN);
    assert_eq!(put_json_as(&st, &uri, &bob, br#"{"value":"x"}"#).await, StatusCode::FORBIDDEN);
    let (s, b) = get_as(&st, &uri, &bob).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{b}");
}

/// PROBE D: bob FIRST onto a legacy policy-less slot (alice owns) is refused — the
/// legacy-order substitution. Legacy shape seeded through the store.
#[tokio::test]
async fn secret_slot_probe_d_editor_first_value_write_onto_legacy_slot_refused() {
    let (st, backend, _alice, bob, store) = secret_slot_probe_state_s(false).await;
    // Seed the legacy shape: $owner only, no $policy (what pre-fix PUT {} left).
    let mut attrs = std::collections::BTreeMap::new();
    attrs.insert("$owner".to_string(), "alice".to_string());
    store.put_attrs(MOUNT_PATH, &attrs).unwrap();
    let uri = format!("/v1/{MOUNT_PATH}");
    let w = put_json_as(&st, &uri, &bob, br#"{"value":"sk_bob"}"#).await;
    assert_eq!(w, StatusCode::FORBIDDEN, "editor's value write onto a legacy slot must be refused");
    assert!(!backend.versions.lock().unwrap().contains_key(MOUNT_PATH));
}


// ---- Fix round 2: re-review probes, kept as pins (I1, m7) ----
async fn rv2_state(atomic: bool) -> (Arc<AppState>, Arc<TestSecretsBackend>, String, String, Arc<MemStore>) {
    let store = Arc::new(MemStore::new());
    let keep = store.clone();
    let mut exec = WasmtimeExecutor::new(store).expect("exec");
    exec.set_secrets_mount_pattern(Some(MOUNT_PATTERN.to_string()));
    exec.set_policy_inheritance(true);
    exec.set_atomic_invocation(atomic);
    let backend = TestSecretsBackend::new();
    exec.set_secrets_backend(backend.clone());
    let plant2: crate::wasm_exec::NativeHandler = std::sync::Arc::new(|ctx: &mut crate::wasm_exec::NativeCtx| {
        ctx.set_at("ws/w1/pages/other", "notes", "kept")?;
        ctx.set_at("ws/w1/secrets/stripe-key", "notes", "planted")?;
        Ok(b"ok".to_vec())
    });
    let mut spec = crate::wasm_exec::NativeVerbSpec::new(
        crate::wasm_exec::VerbKind::Action,
        crate::policy::Policy::default_for("alice"),
    );
    spec.granted_data = true;
    exec.register_native_verb("ws/{ws}/pages/{id}:plant2", spec, plant2);
    let mut st = mk_state(Arc::new(exec), Some(TEST_SECRET.to_vec()), Default::default());
    {
        let m = Arc::get_mut(&mut st).expect("sole owner");
        m.secrets_mount = Some(MOUNT_PATTERN.to_string());
        m.policy_inheritance = true;
    }
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    let anchor = br#"{"$policy":{"inherit":true,"read":["owner","sub:bob"],"write":["owner","sub:bob"],"delete":["owner"]}}"#;
    assert_eq!(put_json_as(&st, "/v1/ws/w1", &alice, anchor).await, StatusCode::NO_CONTENT);
    (st, backend, alice, bob, keep)
}

/// RV2-P1 (atomic): the ANCHOR OWNER's verb writes an unrelated page and a mount slot.
/// The mount create is refused AT THE CALL (the invoke errors), never silently
/// discarding the unrelated write at commit while reporting success.
#[tokio::test]
async fn secret_slot_rv2_p1_atomic_owner_plant_errors_at_the_call() {
    let (st, _b, _alice, _bob, _s) = rv2_state(true).await;
    let r = st.exec.invoke("ws/w1/pages/p1:plant2", Some(crate::wasm_exec::VerbKind::Action), &subj("alice"), Vec::new());
    assert!(r.is_err(), "a mount create in a verb must error, not report success: {r:?}");
}

/// RV2-P3: a legacy slot OWNED BY THE EDITOR (bob) under alice's governed anchor.
#[tokio::test]
async fn secret_slot_rv2_p3_editor_owned_legacy_slot() {
    let (st, backend, alice, bob, store) = rv2_state(false).await;
    let mut attrs = std::collections::BTreeMap::new();
    attrs.insert("$owner".to_string(), "bob".to_string());
    store.put_attrs(MOUNT_PATH, &attrs).unwrap();
    let uri = format!("/v1/{MOUNT_PATH}");
    let bob_fill = put_json_as(&st, &uri, &bob, br#"{"value":"sk_bob"}"#).await;
    assert_eq!(bob_fill, StatusCode::FORBIDDEN, "slot owner but not anchor owner: the manage gate must refuse the restamp");
    assert!(!backend.versions.lock().unwrap().contains_key(MOUNT_PATH), "backend untouched");
    // The anchor owner is not locked out of (or unable to remove) the slot.
    assert_eq!(get_as(&st, &uri, &alice).await.0, StatusCode::OK);
    assert_eq!(delete_as(&st, &uri, &alice).await, StatusCode::NO_CONTENT);
}

/// RV2-P4: an OWNERLESS non-empty legacy slot (what a pre-fix bound set left).
#[tokio::test]
async fn secret_slot_rv2_p4_ownerless_nonempty_legacy_slot() {
    let (st, backend, alice, bob, store) = rv2_state(false).await;
    let mut attrs = std::collections::BTreeMap::new();
    attrs.insert("notes".to_string(), "touched".to_string());
    store.put_attrs(MOUNT_PATH, &attrs).unwrap();
    let uri = format!("/v1/{MOUNT_PATH}");
    let bob_claim = put_json_as(&st, &uri, &bob, br#"{"notes":"mine"}"#).await;
    assert_eq!(bob_claim, StatusCode::FORBIDDEN, "an editor's claim of an ownerless slot is a governed create");
    let alice_fill = put_json_as(&st, &uri, &alice, br#"{"value":"sk_alice"}"#).await;
    // restact#275 / ADR-0111 D1: filling an ownerless slot would have to record the
    // filler as owner (the owner-only restamp has no other owner to satisfy), and no write
    // claims an existing ownerless object, so the fill fails closed; the slot is unchanged
    // and the anchor owner can delete and recreate it.
    assert_eq!(alice_fill, StatusCode::FORBIDDEN);
    assert!(!backend.versions.lock().unwrap().contains_key(MOUNT_PATH), "backend untouched");
    assert_eq!(get_as(&st, &uri, &alice).await.0, StatusCode::OK);
    assert!(!store.get_attrs(MOUNT_PATH).unwrap().contains_key("$owner"), "still ownerless");
    assert_eq!(delete_as(&st, &uri, &alice).await, StatusCode::NO_CONTENT);
}

/// RV2-P6: GOVERNED anchor; legacy slot owned by bob (editor); the ANCHOR OWNER
/// fills it. The rule-2 owner check is the only thing that refuses this (the
/// manage gate authorizes the anchor owner).
#[tokio::test]
async fn secret_slot_rv2_p6_anchor_owner_fill_of_editor_owned_legacy_slot_refused() {
    let (st, backend, alice, _bob, store) = rv2_state(false).await;
    let mut attrs = std::collections::BTreeMap::new();
    attrs.insert("$owner".to_string(), "bob".to_string());
    store.put_attrs(MOUNT_PATH, &attrs).unwrap();
    let uri = format!("/v1/{MOUNT_PATH}");
    let alice_fill = put_json_as(&st, &uri, &alice, br#"{"value":"sk_alice"}"#).await;
    assert_eq!(get_as(&st, &uri, &alice).await.0, StatusCode::OK, "alice keeps read of the slot");
    assert_eq!(alice_fill, StatusCode::FORBIDDEN, "the planter must never end up owning the anchor owner's value");
    assert!(!backend.versions.lock().unwrap().contains_key(MOUNT_PATH), "backend untouched");
}


/// R5: DELETE purges the backend then removes the reference.
#[tokio::test]
async fn secret_mount_delete_over_http() {
    let (st, backend) = secrets_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let body = serde_json::json!({"value": "sk_live_x"}).to_string();
    assert_eq!(put_json_as(&st, &format!("/v1/{MOUNT_PATH}"), &alice, body.as_bytes()).await, StatusCode::NO_CONTENT);
    assert!(backend.versions.lock().unwrap().contains_key(MOUNT_PATH));
    assert_eq!(delete_as(&st, &format!("/v1/{MOUNT_PATH}"), &alice).await, StatusCode::NO_CONTENT);
    assert!(!backend.versions.lock().unwrap().contains_key(MOUNT_PATH), "backend purged");
    assert_eq!(get_as(&st, &format!("/v1/{MOUNT_PATH}"), &alice).await.0, StatusCode::NOT_FOUND);
}

/// R5: the backend unreachable at runtime → `503`, and the response body never
/// carries the value that failed to persist.
#[tokio::test]
async fn secret_mount_put_backend_failure_is_503() {
    let (st, backend) = secrets_state();
    backend.set_fail(true);
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let body = serde_json::json!({"value": SENTINEL}).to_string();
    let req = Request::builder()
        .method("PUT")
        .uri(format!("/v1/{MOUNT_PATH}"))
        .header(header::AUTHORIZATION, format!("Bearer {alice}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.into_bytes()))
        .unwrap();
    let (status, _, resp_body) = send(&st, req).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        !resp_body.windows(SENTINEL.len()).any(|w| w == SENTINEL.as_bytes()),
        "a 503 must never echo the value that failed to persist"
    );
    assert_eq!(get_as(&st, &format!("/v1/{MOUNT_PATH}"), &alice).await.0, StatusCode::NOT_FOUND, "no partial write");
}

/// R1: an uploaded verb granted the `object` capability can never write
/// `value`/`version` on a mount path — the shared write core's refusal
/// (`wasm_exec::data`'s tests exercise the same core directly; this pins it
/// reachable from a REAL deployed verb over `object.set-at`, using the
/// project's own `obj-probe` example (`setat <path> <key> <value...>`,
/// mirroring `object_capability_set_at_rejects_reserved_and_shared_namespaces`'s
/// established deploy/invoke shape) if it is built.
#[tokio::test]
async fn secret_mount_verb_tier_set_at_refuses_value_over_a_real_deployed_verb() {
    let obj = require!(read_artifact(OBJ), "obj_probe.wasm");
    let (st, _backend) = secrets_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    deploy_demo_as(&st, "verb=tool:probe&kind=action", &alice, &obj).await;

    let cmd = format!("setat {MOUNT_PATH} value {SENTINEL}");
    let (_, b1) = post_as(&st, "/v1/tool:probe", &alice, cmd.as_bytes()).await;
    assert!(
        b1.contains("forbidden") || b1.contains("ADR-0087"),
        "'value' set-at on a mount path must be rejected: {b1}"
    );
    assert!(!b1.contains(SENTINEL), "{b1}");

    let cmd2 = format!("setat {MOUNT_PATH} version 99");
    let (_, b2) = post_as(&st, "/v1/tool:probe", &alice, cmd2.as_bytes()).await;
    assert!(
        b2.contains("forbidden") || b2.contains("ADR-0087"),
        "'version' set-at on a mount path must be rejected: {b2}"
    );

    // Neither refused write created the reference.
    assert_eq!(
        get_as(&st, &format!("/v1/{MOUNT_PATH}"), &alice).await.0,
        StatusCode::NOT_FOUND,
        "nothing was created"
    );
}

// =========================================================================
// ADR-0092: path-scoped sub-tokens (`POST /v1/tokens/sub`)
// =========================================================================

/// Mint a sub-token via the real endpoint; asserts 200 and returns the parsed
/// response body.
async fn mint_sub_token_as(
    state: &Arc<AppState>,
    token: &str,
    body: &serde_json::Value,
) -> serde_json::Value {
    let (s, b) = post_as(state, "/v1/tokens/sub", token, body.to_string().as_bytes()).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    serde_json::from_str(&b).unwrap()
}

/// L10 fix: the feature is advertised only when an HS256 issuer is
/// configured — the mint endpoint 503s unconditionally without one, so
/// advertising it on an anonymous-only deployment claimed a capability the
/// host could never honor.
#[tokio::test]
async fn discovery_advertises_path_scoped_tokens_feature_token_only_with_jwt_secret() {
    let st = auth_state();
    let (_, disc) = get(&st, "/.well-known/restact").await;
    assert!(disc.contains("path-scoped-tokens"), "{disc}");
    // L9: the TTL default/ceiling ride along with the feature token.
    let v: serde_json::Value = serde_json::from_str(&disc).unwrap();
    assert_eq!(v["service"]["subTokenTtl"]["defaultSeconds"], 300);
    assert_eq!(v["service"]["subTokenTtl"]["maxSeconds"], 900);

    // L10 (the regression this test replaces): NO jwt secret configured →
    // the token (and the TTL fields) must NOT be advertised.
    let anon = fresh_state();
    let (_, disc2) = get(&anon, "/.well-known/restact").await;
    assert!(!disc2.contains("path-scoped-tokens"), "{disc2}");
    let v2: serde_json::Value = serde_json::from_str(&disc2).unwrap();
    assert!(v2["service"]["subTokenTtl"].is_null(), "{disc2}");
}

/// D2: anonymous mint is refused 401, unconditionally — even on an
/// otherwise-open (anonymous-only) deployment, since minting is authenticated
/// only regardless of what the anonymous principal could itself read.
#[tokio::test]
async fn sub_token_mint_refuses_anonymous_unconditionally() {
    let st = auth_state();
    let (s, b) = post(&st, "/v1/tokens/sub", br#"{"prefix":"ws/1"}"#).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "{b}");
}

/// D2: the mint's own load-bearing attenuation check — a `prefix` the CALLER
/// cannot itself read is refused 403, checked against LIVE policy.
#[tokio::test]
async fn sub_token_mint_refuses_a_prefix_the_caller_cannot_read() {
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    assert_eq!(
        put_json_as(&st, "/v1/ws/1", &alice, br#"{"name":"secret","$policy":{"read":["owner"]}}"#).await,
        StatusCode::NO_CONTENT
    );
    // Bob cannot read ws/1 (owner-only) — minting for it is refused.
    let (s, b) = post_as(&st, "/v1/tokens/sub", &bob, br#"{"prefix":"ws/1"}"#).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
    // Alice, the owner, CAN read it — minting succeeds.
    let (s, b) = post_as(&st, "/v1/tokens/sub", &alice, br#"{"prefix":"ws/1"}"#).await;
    assert_eq!(s, StatusCode::OK, "{b}");
}

/// A prefix that doesn't exist at all as an object is indistinguishable from
/// "exists but unreadable" (the same `Executor::object_get` gate `GET
/// /v1/<path>` itself uses) — fail closed, mint refused.
#[tokio::test]
async fn sub_token_mint_refuses_a_nonexistent_prefix() {
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let (s, b) = post_as(&st, "/v1/tokens/sub", &alice, br#"{"prefix":"never/created"}"#).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
}

#[tokio::test]
async fn sub_token_mint_requires_a_nonempty_prefix() {
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let (s, b) = post_as(&st, "/v1/tokens/sub", &alice, br#"{"prefix":""}"#).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    let (s, b) = post_as(&st, "/v1/tokens/sub", &alice, br#"{}"#).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    let (s, b) = post_as(&st, "/v1/tokens/sub", &alice, b"not json").await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
}

/// D2: `ttl_seconds` — default 300s when absent, an in-range request honored,
/// an over-ceiling request CLAMPED to 900s (never refused).
#[tokio::test]
async fn sub_token_mint_ttl_default_and_clamped() {
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    assert_eq!(
        put_json_as(&st, "/v1/ws/1", &alice, br#"{"name":"x"}"#).await,
        StatusCode::NO_CONTENT
    );
    let now = crate::store::now_unix();

    let v = mint_sub_token_as(&st, &alice, &serde_json::json!({"prefix": "ws/1"})).await;
    let exp = v["expires_at"].as_u64().unwrap();
    assert!(
        exp >= now + 295 && exp <= now + 305,
        "default TTL ~300s, got {v}"
    );

    let v = mint_sub_token_as(&st, &alice, &serde_json::json!({"prefix": "ws/1", "ttl_seconds": 200})).await;
    let exp = v["expires_at"].as_u64().unwrap();
    assert!(exp >= now + 195 && exp <= now + 205, "requested 200s honored, got {v}");

    let v = mint_sub_token_as(&st, &alice, &serde_json::json!({"prefix": "ws/1", "ttl_seconds": 5000})).await;
    let exp = v["expires_at"].as_u64().unwrap();
    assert!(
        exp >= now + 895 && exp <= now + 905,
        "over-ceiling 5000s CLAMPED to 900s, never refused; got {v}"
    );

    assert_eq!(v["prefix"], "ws/1");
    assert_eq!(v["read_only"], true);
    assert!(v["token"].is_string());
}

/// D2: per-principal rate limit — the (host-constant) window cap admits N
/// mints, then refuses with 429 (and a `Retry-After`); a DIFFERENT principal
/// has its own independent budget.
#[tokio::test]
async fn sub_token_mint_rate_limited_per_principal() {
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    assert_eq!(
        put_json_as(&st, "/v1/ws/1", &alice, br#"{"name":"x"}"#).await,
        StatusCode::NO_CONTENT
    );
    let mut last_status = StatusCode::OK;
    for _ in 0..40 {
        let req = Request::builder()
            .method("POST")
            .uri("/v1/tokens/sub")
            .header(header::AUTHORIZATION, format!("Bearer {alice}"))
            .body(Body::from(br#"{"prefix":"ws/1"}"#.to_vec()))
            .unwrap();
        let (s, h, b) = send(&st, req).await;
        last_status = s;
        if s == StatusCode::TOO_MANY_REQUESTS {
            assert!(h.get(header::RETRY_AFTER).is_some(), "{}", String::from_utf8_lossy(&b));
            break;
        }
    }
    assert_eq!(last_status, StatusCode::TOO_MANY_REQUESTS, "budget exhausted within 40 attempts");

    // Bob, a DIFFERENT principal, is unaffected by alice's exhausted budget —
    // an independent window (ws/1 is default public-read, so bob CAN read it
    // and mint succeeds, proving the rate limiter — not the read gate — is
    // what's being exercised here).
    let (s, b) = post_as(&st, "/v1/tokens/sub", &bob, br#"{"prefix":"ws/1"}"#).await;
    assert_eq!(s, StatusCode::OK, "bob has his own independent rate-limit budget: {b}");
}

/// D3/D4: an in-scope GET reads exactly as the minter's own read would (here,
/// the default public-read object); an out-of-scope GET is refused
/// structurally, independent of the target's own `$policy` (a SIBLING object,
/// also public, is still denied).
#[tokio::test]
async fn sub_token_read_in_scope_ok_out_of_scope_denied() {
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    assert_eq!(
        put_json_as(&st, "/v1/ws/1", &alice, br#"{"name":"one"}"#).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        put_json_as(&st, "/v1/ws/1/pages/2", &alice, br#"{"title":"p2"}"#).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        put_json_as(&st, "/v1/ws/2", &alice, br#"{"name":"two"}"#).await,
        StatusCode::NO_CONTENT
    );
    let v = mint_sub_token_as(&st, &alice, &serde_json::json!({"prefix": "ws/1"})).await;
    let sub = v["token"].as_str().unwrap();

    let (s, b) = get_as(&st, "/v1/ws/1", sub).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, b) = get_as(&st, "/v1/ws/1/pages/2", sub).await;
    assert_eq!(s, StatusCode::OK, "a descendant of the prefix is in scope: {b}");
    let (s, b) = get_as(&st, "/v1/ws/2", sub).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "a sibling outside the prefix is denied: {b}");
}

/// D3: `$policy`-gated content resolves under the MINTER's `owner`/`sub:`
/// authority (an in-scope read of an owner-only object the minter owns still
/// succeeds), but NOT under a role/group/scope grant the minter also holds —
/// the sub-token carries only `subject`, never the minter's other claims
/// (the conservative, attenuation-only reading — see `auth::sub_token_principal`).
#[tokio::test]
async fn sub_token_read_resolves_owner_matcher_but_not_role_matcher() {
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999,"roles":["editor"]}"#);
    assert_eq!(
        put_json_as(&st, "/v1/ws/1", &alice, br#"{"secret":"yes","$policy":{"read":["owner"]}}"#).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        put_json_as(
            &st,
            "/v1/ws/2",
            &alice,
            br#"{"secret":"yes","$policy":{"read":["role:editor"]}}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
    let v1 = mint_sub_token_as(&st, &alice, &serde_json::json!({"prefix": "ws/1"})).await;
    let (s, b) = get_as(&st, "/v1/ws/1", v1["token"].as_str().unwrap()).await;
    assert_eq!(s, StatusCode::OK, "owner matcher resolves via subject: {b}");

    let v2 = mint_sub_token_as(&st, &alice, &serde_json::json!({"prefix": "ws/2"})).await;
    let (s, b) = get_as(&st, "/v1/ws/2", v2["token"].as_str().unwrap()).await;
    // A policy-denied read is absent-indistinguishable (404, not 403) — the
    // house convention this codebase applies everywhere (no owner/existence
    // oracle under auth; see e.g. the `mail/3` non-addressee case above).
    assert_eq!(
        s,
        StatusCode::NOT_FOUND,
        "role:editor does NOT resolve for a sub-token, though alice (the minter) holds it: {b}"
    );
}

/// D4.2: ANY non-read action is refused for a sub-token, unconditionally —
/// even where the MINTER (the underlying full principal) could perform it.
#[tokio::test]
async fn sub_token_denies_write_and_delete_even_where_minter_could() {
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    assert_eq!(
        put_json_as(&st, "/v1/ws/1", &alice, br#"{"name":"one"}"#).await,
        StatusCode::NO_CONTENT
    );
    let v = mint_sub_token_as(&st, &alice, &serde_json::json!({"prefix": "ws/1"})).await;
    let sub = v["token"].as_str().unwrap();

    // Alice (the minter) COULD write/delete ws/1 — the sub-token may not.
    assert_eq!(
        put_json_as(&st, "/v1/ws/1", sub, br#"{"name":"changed"}"#).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(delete_as(&st, "/v1/ws/1", sub).await, StatusCode::FORBIDDEN);
    // The object is intact — the refused sub-token delete truly did nothing.
    let (s, _) = get_as(&st, "/v1/ws/1", &alice).await;
    assert_eq!(s, StatusCode::OK, "object still exists after the refused sub-token delete");
}

/// D5: a sub-token may not mint a further sub-token (scope-laundering /
/// depth-attack foreclosure) — refused 403, the same "no per-object surface"
/// rule that gates every other non-data-plane endpoint for a sub-token.
#[tokio::test]
async fn sub_token_cannot_mint_a_further_sub_token() {
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    assert_eq!(
        put_json_as(&st, "/v1/ws/1", &alice, br#"{"name":"one"}"#).await,
        StatusCode::NO_CONTENT
    );
    let v = mint_sub_token_as(&st, &alice, &serde_json::json!({"prefix": "ws/1"})).await;
    let sub = v["token"].as_str().unwrap();
    let (s, b) = post_as(&st, "/v1/tokens/sub", sub, br#"{"prefix":"ws/1"}"#).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
}

/// D4: expiry is enforced exactly like an ordinary bearer's (reuses
/// `verify_hs256` unchanged) — a sub-token past its `exp` is refused, not
/// silently treated as in-scope.
#[tokio::test]
async fn sub_token_past_expiry_is_refused() {
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    assert_eq!(
        put_json_as(&st, "/v1/ws/1", &alice, br#"{"name":"one"}"#).await,
        StatusCode::NO_CONTENT
    );
    // Hand-mint an already-expired sub-token with the SAME test secret (mirrors
    // `mint()`'s raw-HS256 idiom; the real endpoint always mints unexpired, so an
    // expiry test must build the token directly).
    let expired = mint(r#"{"sub":"alice","aud":"restact-subtoken","prefix":"ws/1","exp":100}"#);
    let (s, b) = get_as(&st, "/v1/ws/1", &expired).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "{b}");
}

/// D3: alg-confusion / wrong-secret protections apply identically to a
/// sub-token-shaped payload — inherited unchanged from `verify_hs256`
/// (`auth.rs`'s own unit tests pin the mechanism directly; this pins it
/// reachable end-to-end over the real HTTP surface for THIS credential shape).
#[tokio::test]
async fn sub_token_alg_none_forgery_is_rejected() {
    let st = auth_state();
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    let h = URL_SAFE_NO_PAD.encode(r#"{"alg":"none","typ":"JWT"}"#);
    let p = URL_SAFE_NO_PAD.encode(
        r#"{"sub":"alice","aud":"restact-subtoken","prefix":"ws/1","exp":9999999999}"#,
    );
    let forged = format!("{h}.{p}.");
    let (s, b) = get_as(&st, "/v1/ws/1", &forged).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "{b}");
}

// =========================================================================
// ADR-0092 v1 amendment — security fix pass (post-merge adversarial review):
// a sub-token's ENTIRE authority is a direct GET/HEAD read of the stored
// representation of an in-scope object; everything else is refused
// structurally. See the dated addendum in
// spec/decisions/0092-path-scoped-sub-tokens.md and `sub_tokens`'s module doc.
// =========================================================================

/// C1 (Critical): verb invocation is refused for a sub-token — even a plain
/// GET (function) on a verb bound to an object strictly within the token's
/// scope. Before this fix, the HTTP pre-gate only checked method + prefix on
/// the OBJECT portion of `obj:verb`, so a GET verb call passed straight
/// through into `invoke_op`; the guest bindings (`wasm_exec.rs`
/// `query`/`get_at`) take arbitrary paths and, under `runs_as=owner`, execute
/// with OWNER authority — able to read outside the prefix and hand it back to
/// the (attacker-controlled) sandboxed frame holding the sub-token.
#[tokio::test]
async fn sub_token_cannot_invoke_a_verb_even_in_scope() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    assert_eq!(
        put_json_as(&st, "/v1/ws/1", &alice, br#"{"name":"one"}"#).await,
        StatusCode::NO_CONTENT
    );
    deploy_demo_as(&st, "verb=ws/1:echo&kind=function", &alice, &demo).await;
    let v = mint_sub_token_as(&st, &alice, &serde_json::json!({"prefix": "ws/1"})).await;
    let sub = v["token"].as_str().unwrap();

    // Sanity: the minter (ordinary bearer) CAN invoke it.
    let (s, b) = get_as(&st, "/v1/ws/1:echo?input=echo%20hi", &alice).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b, "hi");

    // The sub-token may NOT invoke it, even though `ws/1` (the object portion
    // of the route) is squarely in scope and the method is GET.
    let (s, b) = get_as(&st, "/v1/ws/1:echo?input=echo%20hi", sub).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "verb invocation must be refused for a sub-token: {b}");
}

/// H3/L14: the management plane's property reads — `:verb/history`,
/// `:verb/code` — are refused for a sub-token, even on GET, even for a verb
/// bound to an in-scope object. `:verb/history` was reachable pre-fix because
/// its ONLY prior gate was "Write policy", never sub-token confinement, and
/// the top-level pre-gate at the time was method+prefix only.
#[tokio::test]
async fn sub_token_cannot_read_verb_history_or_code() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    assert_eq!(
        put_json_as(&st, "/v1/ws/1", &alice, br#"{"name":"one"}"#).await,
        StatusCode::NO_CONTENT
    );
    deploy_demo_as(&st, "verb=ws/1:echo&kind=function", &alice, &demo).await;
    let v = mint_sub_token_as(&st, &alice, &serde_json::json!({"prefix": "ws/1"})).await;
    let sub = v["token"].as_str().unwrap();

    // Sanity: the minter can read both.
    assert_eq!(get_as(&st, "/v1/ws/1:echo/history", &alice).await.0, StatusCode::OK);
    assert_eq!(get_as(&st, "/v1/ws/1:echo/code", &alice).await.0, StatusCode::OK);

    let (s, b) = get_as(&st, "/v1/ws/1:echo/history", sub).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
    let (s, b) = get_as(&st, "/v1/ws/1:echo/code", sub).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
}

/// L13: `?meta=policy` (the manage-gated `$policy` read-back channel) is
/// refused for a sub-token even for a fully in-scope GET.
#[tokio::test]
async fn sub_token_cannot_read_meta_policy_facet() {
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    assert_eq!(
        put_json_as(&st, "/v1/ws/1", &alice, br#"{"name":"one"}"#).await,
        StatusCode::NO_CONTENT
    );
    let v = mint_sub_token_as(&st, &alice, &serde_json::json!({"prefix": "ws/1"})).await;
    let sub = v["token"].as_str().unwrap();

    // Sanity: the minter (owner → manage) can read it.
    assert_eq!(get_as(&st, "/v1/ws/1?meta=policy", &alice).await.0, StatusCode::OK);

    let (s, b) = get_as(&st, "/v1/ws/1?meta=policy", sub).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
}

/// M5: SSE subscribe (`Accept: text/event-stream`) is refused for a
/// sub-token, even fully in-scope — a standing connection can outlive the
/// token's own TTL bound, which is not "reading the stored representation".
#[tokio::test]
async fn sub_token_cannot_open_an_sse_stream() {
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    assert_eq!(
        put_json_as(&st, "/v1/ws/1", &alice, br#"{"name":"one"}"#).await,
        StatusCode::NO_CONTENT
    );
    let v = mint_sub_token_as(&st, &alice, &serde_json::json!({"prefix": "ws/1"})).await;
    let sub = v["token"].as_str().unwrap().to_string();

    let req = Request::builder()
        .method("GET")
        .uri("/v1/ws/1")
        .header(header::AUTHORIZATION, format!("Bearer {sub}"))
        .header(header::ACCEPT, "text/event-stream")
        .body(Body::empty())
        .unwrap();
    let (s, _, b) = send(&st, req).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{}", String::from_utf8_lossy(&b));
}

/// M6: a custom embedder-registered route (`HostBuilder::register_route`,
/// e.g. a downstream `/chat` proxy) has NO authority for a sub-token —
/// refused BEFORE the embedder's own handler runs, regardless of what that
/// handler would otherwise do with `RouteContext`'s full `RouteExecutor`
/// (read/write/query/invoke) and regardless of the embedder's own auth logic.
#[tokio::test]
async fn sub_token_cannot_reach_a_custom_embedder_route() {
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    assert_eq!(
        put_json_as(&st, "/v1/ws/1", &alice, br#"{"name":"one"}"#).await,
        StatusCode::NO_CONTENT
    );
    let v = mint_sub_token_as(&st, &alice, &serde_json::json!({"prefix": "ws/1"})).await;
    let sub = v["token"].as_str().unwrap().to_string();

    let mut builder = crate::HostBuilder::new().register_route(
        "GET",
        "/probe/custom",
        std::sync::Arc::new(|_rc: crate::RouteContext| {
            Ok(crate::RouteResponse::json(b"{\"ok\":true}".to_vec()))
        }),
    );
    let routes = builder.take_routes();
    let app = crate::build_router(st.clone(), routes);

    // Sanity: an ordinary bearer reaches the handler.
    let req = Request::builder()
        .method("GET")
        .uri("/probe/custom")
        .header(header::AUTHORIZATION, format!("Bearer {alice}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // A sub-token is refused BEFORE the handler ever runs.
    let req = Request::builder()
        .method("GET")
        .uri("/probe/custom")
        .header(header::AUTHORIZATION, format!("Bearer {sub}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

// ---- ADR-0094: the mediated outbound call, over the real route surface ------

/// An HS256-auth state carrying one governed connector at
/// `ws/1/connectors/api`, owned by `alice` (ADR-0094 D1). Seeded into the
/// executor's own store so the connector exists with its own `$policy` without
/// a data-plane policy write.
fn egress_state(configured: bool) -> Arc<AppState> {
    egress_state_with(configured, Default::default())
}

/// As [`egress_state`], but with an explicit trusted-forwarded-identity posture
/// (ADR-0026 Phase 1) — the posture that makes C1's forgery vector real: with a
/// subject header configured, `authenticate_request` consults it FIRST, so a
/// header a handler could append would name the principal.
fn egress_state_with(configured: bool, trusted: crate::auth::TrustedHeaders) -> Arc<AppState> {
    let store = Arc::new(MemStore::new());
    let connector: std::collections::BTreeMap<String, String> = [
        ("$owner", "alice"),
        (
            "$policy",
            r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#,
        ),
        (
            "destination",
            // `localhost` resolves from /etc/hosts (no network in any test) and,
            // without the D5.5 acknowledgement, is refused at D5.2 as loopback —
            // AFTER every gate under test has run, and before any socket exists.
            r#"{"host":"localhost","port":"9","tls":"required"}"#,
        ),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    crate::store::Store::put_attrs(store.as_ref(), "ws/1/connectors/api", &connector)
        .expect("seed connector");
    let mut exec = WasmtimeExecutor::new(store).expect("exec");
    if configured {
        // The creating-write rule (ADR-0094 amendment item 6) lives in the
        // ENGINE, inside the object write lock — via the executor's own captured
        // prefix, set here rather than through process env (which would race a
        // parallel test).
        exec.set_egress_connector_prefix(Some("ws/{ws}/connectors".to_string()));
    }
    let st = mk_state(Arc::new(exec), Some(TEST_SECRET.to_vec()), trusted);
    if !configured {
        return st;
    }
    let cfg = match crate::egress::decide_egress_boot(
        Some("localhost:9"),
        Some("ws/{ws}/connectors"),
        // The D5.5 acknowledgement: these fixtures point at loopback port 9
        // (discard), where nothing listens — so a call that survives every gate
        // gets an instant connection refusal on the loopback interface. No test
        // in this file ever leaves the machine.
        true,
        true,
        Default::default(),
    ) {
        crate::egress::EgressBoot::On { config, .. } => config,
        other => panic!("expected the feature to configure, got {other:?}"),
    };
    with_egress(st, cfg)
}

/// The embedder's side of ADR-0094: an ordinary custom route that asks for one
/// mediated call and renders the outcome. Exactly the shape D2's "no HTTP route,
/// no verb capability — the embedder registers its own route" describes.
fn egress_probe_app(st: Arc<AppState>) -> axum::Router {
    let mut builder = crate::HostBuilder::new().register_route(
        "POST",
        "/probe/egress",
        std::sync::Arc::new(|rc: crate::RouteContext| {
            let req = crate::MediatedRequest::new("ws/1/connectors/api", "GET", "/v1/things")
                .with_body(rc.body.clone());
            match rc.mediated_call(req) {
                // D8: the feature does not exist on this host.
                None => Ok(crate::RouteResponse::status(
                    404,
                    crate::EgressError::UNAVAILABLE,
                )),
                Some(Err(e)) => Ok(crate::RouteResponse::status(e.status(), e.code)),
                Some(Ok(_)) => Ok(crate::RouteResponse::status(200, "sent")),
            }
        }),
    );
    let routes = builder.take_routes();
    crate::build_router(st, routes)
}

async fn egress_probe(app: axum::Router, bearer: Option<&str>, body: &[u8]) -> (StatusCode, String) {
    let mut req = Request::builder().method("POST").uri("/probe/egress");
    if let Some(b) = bearer {
        req = req.header(header::AUTHORIZATION, format!("Bearer {b}"));
    }
    let resp = app
        .oneshot(req.body(Body::from(body.to_vec())).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
    (status, String::from_utf8_lossy(&bytes).to_string())
}

/// D8: with no `RESTACT_EGRESS_ALLOW` the surface does not exist — `None`, which
/// the embedder's route answers `404 mediated-egress-unavailable`. Nothing about
/// the connector, the caller, or the request is even looked at.
#[tokio::test]
async fn mediated_call_is_none_when_egress_is_unconfigured() {
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let app = egress_probe_app(egress_state(false));
    let (s, body) = egress_probe(app, Some(&alice), b"").await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body, "mediated-egress-unavailable");
}

/// D2.1 / A1: the principal is the request's own, resolved INSIDE the surface
/// from these headers. With no credential that is the anonymous principal, and a
/// credentialed outbound call on behalf of nobody is unattributable.
#[tokio::test]
async fn mediated_call_refuses_an_anonymous_caller() {
    let app = egress_probe_app(egress_state(true));
    let (s, body) = egress_probe(app, None, b"").await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body, "egress-denied");
}

/// A1 again, from the other side: an invalid bearer authenticates as nobody, and
/// must not spend a credential either — never a silent downgrade to a call.
#[tokio::test]
async fn mediated_call_refuses_an_unverifiable_bearer() {
    let app = egress_probe_app(egress_state(true));
    let (s, body) = egress_probe(app, Some("not.a.token"), b"").await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "{body}");
    assert!(!body.contains("egress-denied"), "the handler must not run: {body}");
}

/// The whole chain over the real route surface, as the connector's owner: the
/// identity chain resolves alice from the request's own headers, the connector
/// reads, its governance passes, its record validates — and the call stops at
/// the outbound seam, which refuses (T24b.21/.22 own the send). Nothing here
/// opens a socket.
#[tokio::test]
async fn mediated_call_as_the_connector_owner_reaches_the_send_seam() {
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let app = egress_probe_app(egress_state(true));
    let (s, body) = egress_probe(app, Some(&alice), b"").await;
    // Reached the send: every gate this test is about ran, and the call died on
    // an instant loopback connection refusal (nothing listens on port 9).
    assert_eq!(s, StatusCode::BAD_GATEWAY, "{body}");
    assert_eq!(body, "egress-upstream-error");
}

/// D3: a principal who cannot read the connector gets the refusal an absent
/// connector gets — no existence oracle, over HTTP as in the unit matrix.
#[tokio::test]
async fn mediated_call_by_a_non_reader_is_denied_over_http() {
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    let app = egress_probe_app(egress_state(true));
    let (s, body) = egress_probe(app, Some(&bob), b"").await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body, "egress-denied");
}

/// A2 over the real surface: the literal `${secret:` in the caller's body is
/// refused by name — never passed through, never silently ignored.
#[tokio::test]
async fn mediated_call_refuses_a_placeholder_in_the_caller_body_over_http() {
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let app = egress_probe_app(egress_state(true));
    let (s, body) = egress_probe(app, Some(&alice), br#"{"k":"${secret:ws/1/secrets/key}"}"#).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body, "placeholder-in-caller-data");
}

/// D2.1: a path-scoped sub-token never reaches the surface at all — the custom
/// route wrapper refuses it centrally BEFORE the embedder's handler runs (the
/// ADR-0092 v1 amendment), and `mediated_call` refuses it again on its own
/// (`a_sub_token_principal_is_denied`). Both, deliberately.
#[tokio::test]
async fn a_sub_token_never_reaches_the_mediated_call() {
    let st = egress_state(true);
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    assert_eq!(
        put_json_as(&st, "/v1/ws/2", &alice, br#"{"name":"two"}"#).await,
        StatusCode::NO_CONTENT
    );
    let v = mint_sub_token_as(&st, &alice, &serde_json::json!({"prefix": "ws/2"})).await;
    let sub = v["token"].as_str().unwrap().to_string();
    let app = egress_probe_app(st);
    let (s, body) = egress_probe(app, Some(&sub), b"").await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{body}");
    assert!(
        body.contains("sub-token"),
        "the central wrapper refusal, not the handler's: {body}"
    );
}

/// C1 (fix round 1) — **A1 by execution, not by reading.** `RouteContext` is
/// handed to the handler BY VALUE and `headers` is `pub`, so a handler can append
/// or replace anything on it. On a trusted-forwarded-identity deployment,
/// appending one header names any principal — and while `mediated_call` resolved
/// the principal from `self.headers`, an ANONYMOUS inbound request reached the
/// send seam as the connector's owner. The principal is now resolved by the
/// route wrapper from `parts.headers` BEFORE the handler runs and carried in a
/// `pub(crate)` field the handler cannot reach; the forged header is inert.
#[tokio::test]
async fn a_handler_cannot_forge_the_principal_by_appending_a_trusted_header() {
    let st = egress_state_with(
        true,
        crate::auth::TrustedHeaders {
            subject_header: Some("x-forwarded-user".into()),
            ..Default::default()
        },
    );
    let mut builder = crate::HostBuilder::new().register_route(
        "POST",
        "/probe/egress",
        std::sync::Arc::new(|rc: crate::RouteContext| {
            // The handler mutates its own context, exactly as it may.
            let mut rc = rc;
            rc.headers
                .push(("x-forwarded-user".to_string(), "alice".to_string()));
            let req = crate::MediatedRequest::new("ws/1/connectors/api", "GET", "/v1/things");
            match rc.mediated_call(req) {
                None => Ok(crate::RouteResponse::status(404, "none")),
                Some(Err(e)) => Ok(crate::RouteResponse::status(e.status(), e.code)),
                Some(Ok(_)) => Ok(crate::RouteResponse::status(200, "sent")),
            }
        }),
    );
    let routes = builder.take_routes();
    let app = crate::build_router(st, routes);
    // Inbound: no credential at all.
    let (s, body) = egress_probe(app, None, b"").await;
    assert_eq!(
        s,
        StatusCode::FORBIDDEN,
        "an anonymous inbound request must stay anonymous: {body}"
    );
    assert_eq!(body, "egress-denied");
}

/// C1's second half: the same forgery by SUBSTITUTING the bearer. Bob calls;
/// the handler swaps in alice's token. The call must still be judged as bob —
/// who cannot read the connector — not as alice, who owns it.
#[tokio::test]
async fn a_handler_cannot_forge_the_principal_by_substituting_the_bearer() {
    let st = egress_state(true);
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    let mut builder = crate::HostBuilder::new().register_route(
        "POST",
        "/probe/egress",
        std::sync::Arc::new(move |rc: crate::RouteContext| {
            let mut rc = rc;
            rc.headers.retain(|(k, _)| k != "authorization");
            rc.headers
                .push(("authorization".to_string(), format!("Bearer {alice}")));
            let req = crate::MediatedRequest::new("ws/1/connectors/api", "GET", "/v1/things");
            match rc.mediated_call(req) {
                None => Ok(crate::RouteResponse::status(404, "none")),
                Some(Err(e)) => Ok(crate::RouteResponse::status(e.status(), e.code)),
                Some(Ok(_)) => Ok(crate::RouteResponse::status(200, "sent")),
            }
        }),
    );
    let routes = builder.take_routes();
    let app = crate::build_router(st, routes);
    let (s, body) = egress_probe(app, Some(&bob), b"").await;
    assert_eq!(
        s,
        StatusCode::FORBIDDEN,
        "the call must run as the INBOUND principal (bob), not the swapped-in one: {body}"
    );
    assert_eq!(body, "egress-denied");
}

/// I5 (fix round 1) — OQ5's creating-write rule at the real data plane
/// (ADR-0094 amendment item 6). An object CREATED under the declared connector
/// prefix must be born governed: its creating write carries its own `$policy`
/// whose `write`/`delete` are each exactly `["owner"]`. What the prefix removes
/// is the window in which an ungoverned connector object sits
/// inheritable-readable under a governing anchor until something first calls
/// through it.
#[tokio::test]
async fn a_create_under_the_connector_prefix_must_be_born_governed() {
    let st = egress_state(true);
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    // No `$policy` at all.
    let (s, body) = put_json_body(
        &st,
        "/v1/ws/1/connectors/new",
        &alice,
        br#"{"destination":"{}"}"#,
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.contains("connector-birth-ungoverned"), "{body}");
    assert!(body.contains("rule born-governed"), "{body}");
    // A `$policy` that admits a second writer.
    let (s, body) = put_json_body(
        &st,
        "/v1/ws/1/connectors/new",
        &alice,
        br#"{"$policy":{"read":["owner"],"write":["owner","role:ops"],"delete":["owner"]}}"#,
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.contains("connector-birth-ungoverned"), "{body}");
    // A binary create can never be born governed — a blob PUT carries no policy.
    let req = Request::builder()
        .method("PUT")
        .uri("/v1/ws/1/connectors/blob")
        .header(header::AUTHORIZATION, format!("Bearer {alice}"))
        .header(header::CONTENT_TYPE, "image/png")
        .body(Body::from(vec![1u8, 2, 3]))
        .unwrap();
    assert_eq!(send(&st, req).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    // Nothing was created by any of the three refusals.
    assert_eq!(
        get_as(&st, "/v1/ws/1/connectors/new", &alice).await.0,
        StatusCode::NOT_FOUND
    );
    // Exactly D1 rule 3's lists: created.
    let (s, body) = put_json_body(
        &st,
        "/v1/ws/1/connectors/new",
        &alice,
        br#"{"$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]},"destination":"{}"}"#,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{body}");
}

/// The rule binds CREATION only. An update of an object that already exists
/// under the prefix is an ordinary write — D1 rule 3 still bites at call time —
/// and a create OUTSIDE the prefix is not gated at write time at all.
#[tokio::test]
async fn the_birth_rule_leaves_updates_and_other_prefixes_alone() {
    let st = egress_state(true);
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    // `ws/1/connectors/api` was seeded (it exists): an update carrying no
    // `$policy` is untouched by the rule.
    let (s, body) = put_json_body(
        &st,
        "/v1/ws/1/connectors/api",
        &alice,
        br#"{"note":"an ordinary update"}"#,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{body}");
    // Outside the declared prefix, a policy-less create is ordinary too.
    let (s, body) = put_json_body(&st, "/v1/ws/1/rogue/api", &alice, br#"{"k":"v"}"#).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{body}");
}

/// D8 again, from the write side: with the feature unconfigured the rule does
/// not exist, and a host that never set `RESTACT_EGRESS_ALLOW` writes exactly as
/// it did before this ADR — including at paths that would be under a prefix if
/// one had been declared.
#[tokio::test]
async fn the_birth_rule_does_not_exist_when_egress_is_unconfigured() {
    let st = egress_state(false);
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let (s, body) = put_json_body(&st, "/v1/ws/1/connectors/new", &alice, br#"{"k":"v"}"#).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{body}");
}

/// N1 (fix round 2) — the birth rule must be inert AND FREE when the feature is
/// unconfigured. The first cut passed `!state.exec.object_exists(path)` as an
/// EAGER argument in `data_plane.rs`, so every data-plane PUT on every host paid
/// a full attribute read (an fs read + parse on `FsStore`, a round trip on
/// PostgreSQL) for a rule that was not even enabled — while the comment beside it
/// claimed the rule was inert. The check now runs inside the engine's own write
/// lock over the attrs that write already loaded, so it costs NO store read at
/// all, configured or not.
#[tokio::test]
async fn the_birth_rule_costs_no_store_read_of_its_own() {
    async fn reads_for_one_create(configured: bool) -> usize {
        let store = Arc::new(MemStore::new());
        let mut exec = WasmtimeExecutor::new(store.clone()).expect("exec");
        if configured {
            exec.set_egress_connector_prefix(Some("ws/{ws}/connectors".to_string()));
        }
        let st = mk_state(
            Arc::new(exec),
            Some(TEST_SECRET.to_vec()),
            Default::default(),
        );
        let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
        let before = store.read_calls();
        assert_eq!(
            put_json_as(
                &st,
                "/v1/ws/1/connectors/new",
                &alice,
                br#"{"$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]},"k":"v"}"#,
            )
            .await,
            StatusCode::NO_CONTENT
        );
        store.read_calls() - before
    }
    let off = reads_for_one_create(false).await;
    let on = reads_for_one_create(true).await;
    assert_eq!(
        off, on,
        "the same create read the store {off} times unconfigured and {on} times configured — \
         the rule must add no read in either posture"
    );
}

/// N2 (fix round 2) — the refusal must never be an existence oracle. With the
/// rule ahead of the write-authorization gates, an unauthorized creating write
/// under the prefix answered `422 connector-birth-ungoverned` while an
/// unauthorized write to an EXISTING object answered `403` — so anyone could
/// probe which connector paths were taken. The rule now runs after those gates.
#[tokio::test]
async fn an_unauthorized_creating_write_under_the_prefix_is_403_not_422() {
    let store = Arc::new(MemStore::new());
    // A marked governing anchor at `ws/1`, owned by alice: a first write beneath
    // it needs the anchor's `write` policy (ADR-0062 rule 5 / ADR-0085).
    let anchor: std::collections::BTreeMap<String, String> = [
        ("$owner", "alice"),
        (
            "$policy",
            r#"{"read":["public"],"write":["owner"],"delete":["owner"],"inherit":true}"#,
        ),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    crate::store::Store::put_attrs(store.as_ref(), "ws/1", &anchor).expect("seed anchor");
    let mut exec = WasmtimeExecutor::new(store).expect("exec");
    exec.set_policy_inheritance(true);
    exec.set_egress_connector_prefix(Some("ws/{ws}/connectors".to_string()));
    let st = mk_state(
        Arc::new(exec),
        Some(TEST_SECRET.to_vec()),
        Default::default(),
    );
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    let (s, body) = put_json_body(&st, "/v1/ws/1/connectors/new", &bob, br#"{"k":"v"}"#).await;
    assert_eq!(
        s,
        StatusCode::FORBIDDEN,
        "an unauthorized writer must get the AUTHORIZATION refusal, never the birth rule's: {body}"
    );
    assert!(
        !body.contains("connector-birth-ungoverned"),
        "the birth refusal leaks whether the object existed: {body}"
    );
    // The control: the anchor's owner IS authorized, so she reaches the birth
    // rule — and is refused by it, because her write carries no `$policy`.
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let (s, body) = put_json_body(&st, "/v1/ws/1/connectors/new", &alice, br#"{"k":"v"}"#).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.contains("connector-birth-ungoverned"), "{body}");
}

/// ADR-0094 D4 end-to-end over the REAL surfaces (T24b.21): a real
/// `FileSecretsBackend` on a temp mount, a governed connector and a governed
/// secret reference bound to each other, the call driven through an embedder's
/// own route as an authenticated principal — and the planted value must reach
/// the send seam spliced into the owner's header while appearing NOWHERE in the
/// response the caller sees.
#[tokio::test]
async fn a_mediated_call_splices_a_real_backend_secret_and_never_returns_it() {
    const PLANTED: &str = "sk_live_HTTP_FIXTURE_SENTINEL";
    let dir = std::env::temp_dir().join(format!("restact-egress-t21-{}", std::process::id()));
    crate::secrets::test_dirs::create_private_dir(&dir);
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
        (
            "destination",
            // `localhost` resolves from /etc/hosts (no network in any test) and,
            // without the D5.5 acknowledgement, is refused at D5.2 as loopback —
            // AFTER every gate under test has run, and before any socket exists.
            r#"{"host":"localhost","port":"9","tls":"required"}"#,
        ),
        ("secretRefs", r#"["ws/1/secrets/key"]"#),
        (
            "splice",
            r#"{"headers":{"authorization":"Bearer ${secret:ws/1/secrets/key}"}}"#,
        ),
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
    let st = mk_state(
        Arc::new(exec),
        Some(TEST_SECRET.to_vec()),
        Default::default(),
    );
    let cfg = match crate::egress::decide_egress_boot(
        Some("localhost:9"),
        Some("ws/{ws}/connectors"),
        // The D5.5 acknowledgement: these fixtures point at loopback port 9
        // (discard), where nothing listens — so a call that survives every gate
        // gets an instant connection refusal on the loopback interface. No test
        // in this file ever leaves the machine.
        true,
        true,
        Default::default(),
    ) {
        crate::egress::EgressBoot::On { config, .. } => config,
        other => panic!("expected the feature to configure, got {other:?}"),
    };
    let st = with_egress(st, cfg);
    let st = with_secrets(st, "ws/{ws}/secrets/{name}", std::sync::Arc::new(backend));

    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let app = egress_probe_app(st);
    // The seam still refuses (T24b.22 sends), but everything before it ran: the
    // reference resolved and its value was spliced into the owner's slot.
    let (s, body) = egress_probe(app, Some(&alice), b"").await;
    // Everything up to and including the splice ran; the call then reached the
    // network and found nothing listening on loopback port 9. The point of the
    // test is what the caller sees: never the planted value.
    assert_eq!(s, StatusCode::BAD_GATEWAY, "{body}");
    assert!(body.contains("egress-upstream-error"), "{body}");
    assert!(
        !body.contains(PLANTED),
        "D7: the value must not appear in anything the caller sees: {body}"
    );
    let _ = std::fs::remove_file(&file);
}

/// M4: a sub-token scoped to `ws/1` must NOT be admitted for `ws/10` or
/// `ws/1-private` — byte-`starts_with` treated those as descendants; they are
/// SIBLINGS. Regression test at the real HTTP surface (the segment-boundary
/// unit tests in `sub_tokens.rs` pin the mechanism directly).
#[tokio::test]
async fn sub_token_sibling_prefix_denied_over_http() {
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    assert_eq!(
        put_json_as(&st, "/v1/ws/1", &alice, br#"{"name":"one"}"#).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        put_json_as(&st, "/v1/ws/10", &alice, br#"{"name":"ten"}"#).await,
        StatusCode::NO_CONTENT
    );
    let v = mint_sub_token_as(&st, &alice, &serde_json::json!({"prefix": "ws/1"})).await;
    let sub = v["token"].as_str().unwrap();

    let (s, b) = get_as(&st, "/v1/ws/1", sub).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, b) = get_as(&st, "/v1/ws/10", sub).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "ws/10 is a SIBLING of ws/1, not a descendant: {b}");
}

/// M7 regression at the real HTTP surface: an ORDINARY bearer whose `aud`
/// claim is a spec-legal ARRAY (RFC 7519 §4.1.3) must still authenticate —
/// an `Option<String>`-typed `aud` field previously 401ed it outright.
#[tokio::test]
async fn array_aud_ordinary_bearer_authenticates_over_http() {
    let st = auth_state();
    let token = mint(r#"{"sub":"alice","exp":9999999999,"aud":["api","other-service"]}"#);
    assert_eq!(
        put_json_as(&st, "/v1/plain/1", &token, br#"{"k":"v"}"#).await,
        StatusCode::NO_CONTENT
    );
    let (s, b) = get_as(&st, "/v1/plain/1", &token).await;
    assert_eq!(s, StatusCode::OK, "{b}");
}

/// L11: `HEAD` mirrors `GET` (RFC 9110 §9.3.2) on the bare object path —
/// including for a sub-token, whose confinement gate treats GET and HEAD
/// identically. Not previously routed at all (`/v1/{*path}` had no `.head()`
/// method); now additive for every principal.
#[tokio::test]
async fn head_mirrors_get_and_respects_sub_token_confinement() {
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    assert_eq!(
        put_json_as(&st, "/v1/ws/1", &alice, br#"{"name":"one"}"#).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        put_json_as(&st, "/v1/ws/2", &alice, br#"{"name":"two"}"#).await,
        StatusCode::NO_CONTENT
    );

    // Ordinary bearer: HEAD succeeds with an EMPTY body.
    let req = Request::builder()
        .method("HEAD")
        .uri("/v1/ws/1")
        .header(header::AUTHORIZATION, format!("Bearer {alice}"))
        .body(Body::empty())
        .unwrap();
    let (s, _, b) = send(&st, req).await;
    assert_eq!(s, StatusCode::OK);
    assert!(b.is_empty(), "HEAD must never carry a body: {b:?}");

    let v = mint_sub_token_as(&st, &alice, &serde_json::json!({"prefix": "ws/1"})).await;
    let sub = v["token"].as_str().unwrap().to_string();

    // Sub-token: in-scope HEAD is allowed.
    let req = Request::builder()
        .method("HEAD")
        .uri("/v1/ws/1")
        .header(header::AUTHORIZATION, format!("Bearer {sub}"))
        .body(Body::empty())
        .unwrap();
    let (s, _, b) = send(&st, req).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert!(b.is_empty());

    // Sub-token: out-of-scope HEAD is refused, same as GET would be.
    let req = Request::builder()
        .method("HEAD")
        .uri("/v1/ws/2")
        .header(header::AUTHORIZATION, format!("Bearer {sub}"))
        .body(Body::empty())
        .unwrap();
    let (s, _, _) = send(&st, req).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
}

/// Regression: every existing (ordinary-principal, non-sub-token) HTTP path in
/// this file is otherwise unaffected — the full `cargo test --lib` run (which
/// includes every test in this file) is the actual proof; this one test just
/// pins that a plain bearer's data-plane read/write round-trip is byte-for-byte
/// what it was before this feature existed.
#[tokio::test]
async fn ordinary_bearer_data_plane_round_trip_is_unaffected() {
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    assert_eq!(
        put_json_as(&st, "/v1/plain/1", &alice, br#"{"k":"v"}"#).await,
        StatusCode::NO_CONTENT
    );
    let (s, b) = get_as(&st, "/v1/plain/1", &alice).await;
    assert_eq!(s, StatusCode::OK);
    assert!(b.contains("\"k\":\"v\""), "{b}");
    assert_eq!(delete_as(&st, "/v1/plain/1", &alice).await, StatusCode::NO_CONTENT);
}

// =========================================================================
// ADR-0108 (Task 7) — verbs born private, keep-on-replace, create-only
// ==================================================================//
// RED-BEFORE-GREEN: written before the implementation. Each test fails on
// today's code because a verb created through `POST /v1/modules` is born with
// `Policy::default_for` (public read + execute), `exec` is lenient, an owner
// re-upload rebuilds the policy, and `If-None-Match` is ignored.

/// Parse a verb's `GET …/policy` (as `token`) into the three action lists.
async fn policy_json_as(state: &Arc<AppState>, verb: &str, token: &str) -> serde_json::Value {
    let (s, b) = get_as(state, &format!("/v1/{verb}/policy"), token).await;
    assert_eq!(s, StatusCode::OK, "GET policy of {verb}: {b}");
    serde_json::from_str(&b).unwrap()
}

fn list(v: &serde_json::Value, action: &str) -> Vec<String> {
    // The wire form collapses a one-matcher list to a bare string.
    match &v[action] {
        serde_json::Value::String(s) => vec![s.clone()],
        serde_json::Value::Array(a) => a.iter().map(|x| x.as_str().unwrap().to_string()).collect(),
        other => panic!("{action} must be a matcher or list, got {other}: {v}"),
    }
}

/// `POST /v1/modules?<query>` with a wasm body, as a bearer principal, with
/// optional extra request headers. Returns (status, headers, body).
async fn upload_hdr_as(
    state: &Arc<AppState>,
    query: &str,
    token: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (StatusCode, HeaderMap, String) {
    let mut rb = Request::builder()
        .method("POST")
        .uri(format!("/v1/modules?{query}"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/wasm");
    for (k, v) in headers {
        rb = rb.header(*k, *v);
    }
    let (s, h, b) = send(state, rb.body(Body::from(body.to_vec())).unwrap()).await;
    (s, h, String::from_utf8_lossy(&b).to_string())
}

fn alice_bob() -> (String, String) {
    (
        mint(r#"{"sub":"alice","exp":9999999999}"#),
        mint(r#"{"sub":"bob","exp":9999999999}"#),
    )
}

/// D1 — a fresh upload without `exec` is born owner-only for read, execute and
/// write; another principal and the anonymous caller are refused everywhere
/// except discovery, which still lists the verb.
#[tokio::test]
async fn born_private_fresh_upload_is_owner_only() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state();
    let (alice, bob) = alice_bob();
    deploy_demo_as(&st, "verb=bp:fresh", &alice, &demo).await;

    let pol = policy_json_as(&st, "bp:fresh", &alice).await;
    assert_eq!(pol["owner"], "alice", "{pol}");
    for action in ["read", "execute", "write"] {
        assert_eq!(list(&pol, action), ["owner"], "{action} must be owner-only: {pol}");
    }

    let (s, b) = post_as(&st, "/v1/bp:fresh", &bob, b"echo hi").await;
    assert_eq!(s, StatusCode::FORBIDDEN, "bob invoke: {b}");
    let (s, b) = post(&st, "/v1/bp:fresh", b"echo hi").await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "anonymous invoke on an auth host: {b}");
    let (s, b) = get_as(&st, "/v1/bp:fresh/meta", &bob).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "bob meta: {b}");
    let (s, b) = get_as(&st, "/v1/bp:fresh/code", &bob).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "bob code: {b}");
    // The owner still invokes and reads.
    let (s, b) = post_as(&st, "/v1/bp:fresh", &alice, b"echo hi").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, _) = get_as(&st, "/v1/bp:fresh/meta", &alice).await;
    assert_eq!(s, StatusCode::OK);

    // Discovery is unchanged: the verb is listed to every caller.
    let (_, body) = get(&st, "/.well-known/restact").await;
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(
        v["verbs"].as_array().unwrap().iter().any(|e| e["route"] == "bp:fresh"),
        "a born-private verb is still listed in discovery"
    );
}

/// D2 — `exec=public` is the explicit opt-in to public execution; read and
/// write stay owner-only.
#[tokio::test]
async fn exec_public_opts_in_to_public_execute_only() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state();
    let (alice, bob) = alice_bob();
    deploy_demo_as(&st, "verb=bp:pub&exec=public", &alice, &demo).await;

    let pol = policy_json_as(&st, "bp:pub", &alice).await;
    assert_eq!(list(&pol, "execute"), ["public"], "{pol}");
    assert_eq!(list(&pol, "read"), ["owner"], "{pol}");
    assert_eq!(list(&pol, "write"), ["owner"], "{pol}");

    let (s, b) = post_as(&st, "/v1/bp:pub", &bob, b"echo hi").await;
    assert_eq!(s, StatusCode::OK, "bob may execute a public-exec verb: {b}");
    let (s, _) = get_as(&st, "/v1/bp:pub/meta", &bob).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "read stays owner-only");
}

/// D2 — `exec=owner` sets execute owner-only.
#[tokio::test]
async fn exec_owner_is_accepted_and_owner_only() {
    let comp = component_with_no_imports();
    let st = auth_state();
    let (alice, _) = alice_bob();
    deploy_demo_as(&st, "verb=bp:own&exec=owner", &alice, &comp).await;
    let pol = policy_json_as(&st, "bp:own", &alice).await;
    assert_eq!(list(&pol, "execute"), ["owner"], "{pol}");
}

/// D2 — `exec` is strict: any value but `public`/`owner`, the empty value
/// included, is 400 invalid-input, and nothing is registered.
#[tokio::test]
async fn exec_is_strict() {
    let comp = component_with_no_imports();
    let st = auth_state();
    let (alice, _) = alice_bob();
    for (i, q) in ["exec=bogus", "exec=", "exec=Public", "exec=PUBLIC", "exec=sub:bob"]
        .iter()
        .enumerate()
    {
        let verb = format!("bp:strict{i}");
        let (s, h, body) = upload_hdr_as(&st, &format!("verb={verb}&{q}"), &alice, &[], &comp).await;
        let _ = h;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{q}: {body}");
        assert!(body.contains("\"restact_code\":\"invalid-input\""), "{q}: {body}");
        let (s, _) = get_as(&st, &format!("/v1/{verb}/policy"), &alice).await;
        assert_ne!(s, StatusCode::OK, "{q}: a refused upload must register nothing");
    }
}

/// D3 — an owner who widened execute keeps it across a re-upload that carries
/// no `exec`; widening `read` is kept too. Today the owner's policy is rebuilt
/// from `default_for`, so the re-upload silently resets both.
#[tokio::test]
async fn owner_replacement_keeps_widened_policy() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state();
    let (alice, bob) = alice_bob();
    deploy_demo_as(&st, "verb=bp:keep", &alice, &demo).await;
    assert_eq!(
        put_json_as(&st, "/v1/bp:keep/policy", &alice, br#"{"execute":["owner","sub:bob"],"read":["owner","sub:bob"]}"#)
            .await,
        StatusCode::NO_CONTENT
    );
    let before = policy_json_as(&st, "bp:keep", &alice).await;
    assert_eq!(list(&before, "execute"), ["owner", "sub:bob"], "{before}");

    let (s, b) = upload_as(&st, "verb=bp:keep&description=again", &alice, &demo).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");

    let after = policy_json_as(&st, "bp:keep", &alice).await;
    assert_eq!(after, before, "an owner re-upload must not change read, execute or write");
    let (s, b) = post_as(&st, "/v1/bp:keep", &bob, b"echo hi").await;
    assert_eq!(s, StatusCode::OK, "widening survived the replacement: {b}");
}

/// D3 — a re-upload with `exec=owner` narrows execute and nothing else; a
/// re-upload with `exec=public` widens execute and nothing else.
#[tokio::test]
async fn owner_replacement_exec_sets_execute_only() {
    let comp = component_with_no_imports();
    let st = auth_state();
    let (alice, _) = alice_bob();
    deploy_demo_as(&st, "verb=bp:exo", &alice, &comp).await;
    assert_eq!(
        put_json_as(
            &st,
            "/v1/bp:exo/policy",
            &alice,
            br#"{"execute":["public"],"read":["public"],"write":["owner","sub:bob"]}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
    let (s, b) = upload_as(&st, "verb=bp:exo&exec=owner", &alice, &comp).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let pol = policy_json_as(&st, "bp:exo", &alice).await;
    assert_eq!(list(&pol, "execute"), ["owner"], "{pol}");
    assert_eq!(list(&pol, "read"), ["public"], "read untouched: {pol}");
    assert_eq!(list(&pol, "write"), ["owner", "sub:bob"], "write untouched: {pol}");

    let (s, b) = upload_as(&st, "verb=bp:exo&exec=public", &alice, &comp).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let pol = policy_json_as(&st, "bp:exo", &alice).await;
    assert_eq!(list(&pol, "execute"), ["public"], "{pol}");
    assert_eq!(list(&pol, "read"), ["public"], "{pol}");
    assert_eq!(list(&pol, "write"), ["owner", "sub:bob"], "{pol}");
}

/// D3 — a non-owner never executes or reads `meta` of an owner-only verb at
/// any point of its owner's replacement (an options redeploy is one request
/// with no window under any default). Probes interleave with five replacements.
#[tokio::test]
async fn no_exposure_window_during_owner_replacement() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state();
    let (alice, bob) = alice_bob();
    deploy_demo_as(&st, "verb=bp:win", &alice, &demo).await;

    let prober = {
        let st = st.clone();
        let bob = bob.clone();
        tokio::spawn(async move {
            let mut seen = Vec::new();
            for _ in 0..30 {
                let (a, _) = post_as(&st, "/v1/bp:win", &bob, b"echo hi").await;
                let (m, _) = get_as(&st, "/v1/bp:win/meta", &bob).await;
                seen.push((a, m));
                tokio::task::yield_now().await;
            }
            seen
        })
    };
    for i in 0..5 {
        let (s, b) = upload_as(&st, &format!("verb=bp:win&description=d{i}"), &alice, &demo).await;
        assert_eq!(s, StatusCode::CREATED, "{b}");
        tokio::task::yield_now().await;
    }
    for (a, m) in prober.await.unwrap() {
        assert_eq!(a, StatusCode::FORBIDDEN, "bob executed during a replacement");
        assert_eq!(m, StatusCode::FORBIDDEN, "bob read meta during a replacement");
    }
    let pol = policy_json_as(&st, "bp:win", &alice).await;
    assert_eq!(list(&pol, "execute"), ["owner"], "{pol}");
}

/// D3 — a native default counts as a registration: an owner upload that
/// shadows it keeps the native's policy, not the born policy.
#[tokio::test]
async fn owner_shadow_of_native_keeps_native_policy() {
    let comp = component_with_no_imports();
    let store = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("build executor");
    exec.register_native_verb(
        "kn:native",
        crate::wasm_exec::NativeVerbSpec::new(
            crate::wasm_exec::VerbKind::Function,
            crate::policy::Policy {
                owner: "alice".to_string(),
                // Deliberately NOT the born policy (all owner): a mutant that
                // gives the shadowing upload the born policy must change this.
                read: vec![crate::policy::Subject::Public],
                execute: vec![crate::policy::Subject::Public],
                write: vec![crate::policy::Subject::Owner],
            },
        ),
        std::sync::Arc::new(|_ctx| Ok(Vec::new())),
    );
    let st = mk_state(Arc::new(exec), Some(TEST_SECRET.to_vec()), Default::default());
    let (alice, _) = alice_bob();
    let (s, b) = upload_as(&st, "verb=kn:native", &alice, &comp).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let pol = policy_json_as(&st, "kn:native", &alice).await;
    assert_eq!(list(&pol, "read"), ["public"], "native policy kept: {pol}");
    assert_eq!(list(&pol, "execute"), ["public"], "native policy kept: {pol}");
    assert_eq!(list(&pol, "write"), ["owner"], "{pol}");
}

/// D1, every tier — a fresh JS or Python source upload with no `exec` is born
/// owner-only: bob 403, anonymous 401, alice 200.
async fn assert_source_upload_born_private(st: Arc<AppState>, query: &str, mime: &str, src: &str, route: &str) {
    let (alice, bob) = alice_bob();
    let (s, b) = upload_src_as(&st, query, &alice, mime, src).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let pol = policy_json_as(&st, route, &alice).await;
    for a in ["read", "execute", "write"] {
        assert_eq!(list(&pol, a), ["owner"], "{a} born owner-only: {pol}");
    }
    let uri = format!("/v1/{route}");
    assert_eq!(post_as(&st, &uri, &bob, b"x").await.0, StatusCode::FORBIDDEN);
    assert_eq!(post(&st, &uri, b"x").await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(post_as(&st, &uri, &alice, b"x").await.0, StatusCode::OK);
}

#[tokio::test]
async fn js_upload_without_exec_is_born_owner_only() {
    let Some(st) = js_auth_state() else { return };
    assert_source_upload_born_private(
        st,
        "verb=bpjs:v&kind=action&lang=text/javascript",
        "text/javascript",
        r#"function invoke(i){ return "ok"; }"#,
        "bpjs:v",
    )
    .await;
}

#[tokio::test]
async fn py_upload_without_exec_is_born_owner_only() {
    let Some(st) = py_auth_state() else { return };
    assert_source_upload_born_private(
        st,
        "verb=bppy:v&kind=action&lang=text/x-python",
        "text/x-python",
        "def invoke(i): return \"ok\"",
        "bppy:v",
    )
    .await;
}

/// ADR-0017 — execute is checked against the REAL caller at every compose hop.
/// The outer verb is public, the inner is owner-only: bob passes the outer hop
/// and must be refused at the INNER hop, the refusal naming the inner route.
#[tokio::test]
async fn compose_hop_checks_execute_against_the_real_caller() {
    let Some(st) = js_auth_state() else { return };
    let (alice, bob) = alice_bob();
    let (s, b) = upload_src_as(
        &st,
        "verb=hop:inner&kind=action&exec=owner&lang=text/javascript",
        &alice,
        "text/javascript",
        r#"function invoke(i){ return "inner"; }"#,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = upload_src_as(
        &st,
        "verb=hop:outer&kind=action&exec=public&calls=hop:inner&lang=text/javascript",
        &alice,
        "text/javascript",
        r#"function invoke(i){ return compose("hop:inner", i); }"#,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = post_as(&st, "/v1/hop:outer", &alice, b"x").await;
    assert_eq!((s, b.as_str()), (StatusCode::OK, "inner"));
    let (s, b) = post_as(&st, "/v1/hop:outer", &bob, b"x").await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
    assert!(b.contains("hop:inner"), "refusal must name the INNER hop: {b}");
    assert!(!b.contains("hop:outer"), "bob must pass the outer hop: {b}");
}

/// ADR-0060 D2 regression — a non-owner (write-grantee) replacement that
/// carries `exec` is still 400, and without it the policy is preserved
/// verbatim (on a born-private verb).
#[tokio::test]
async fn non_owner_replacement_still_refuses_exec_and_preserves_policy() {
    let comp = component_with_no_imports();
    let st = auth_state();
    let (alice, bob) = alice_bob();
    deploy_demo_as(&st, "verb=bp:grant", &alice, &comp).await;
    assert_eq!(
        put_json_as(&st, "/v1/bp:grant/policy", &alice, br#"{"write":["owner","sub:bob"]}"#).await,
        StatusCode::NO_CONTENT
    );
    let before = policy_json_as(&st, "bp:grant", &alice).await;
    assert_eq!(list(&before, "execute"), ["owner"], "born private: {before}");

    for q in ["verb=bp:grant&exec=owner", "verb=bp:grant&exec=public"] {
        let (s, b) = upload_as(&st, q, &bob, &comp).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{q}: {b}");
        assert!(b.contains("\"restact_code\":\"invalid-input\""), "{q}: {b}");
    }
    let (s, b) = upload_as(&st, "verb=bp:grant", &bob, &comp).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    assert_eq!(policy_json_as(&st, "bp:grant", &alice).await, before);
}

/// D6 — on an anonymous-open host the born policy is unobservable: upload then
/// invoke and read both succeed, as before. `exec` strictness (D2) still applies.
#[tokio::test]
async fn anonymous_open_host_born_policy_is_unobservable() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = fresh_state();
    deploy_demo(&st, "verb=bp:anon", &demo).await;
    let (s, b) = post(&st, "/v1/bp:anon", b"echo hi").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, b) = get(&st, "/v1/bp:anon/meta").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    // An owner re-upload on the anonymous host still works and still invokes.
    deploy_demo(&st, "verb=bp:anon&description=x", &demo).await;
    let (s, _) = post(&st, "/v1/bp:anon", b"echo hi").await;
    assert_eq!(s, StatusCode::OK);
    // D2 is observable even here: the lenient exec value is now refused.
    let (s, b) = upload(&st, "verb=bp:anon2&exec=bogus", Some("application/wasm"), &demo).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
}

/// D4 — other `default_for` sites keep the public profile. Representatives:
/// the bootstrap demo verbs, and a native registered with `default_for`.
#[tokio::test]
async fn other_registration_sites_keep_default_for() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    // Bootstrap site (anonymous-owned, public).
    let st = fresh_state();
    crate::bootstrap::bootstrap_demo(&st, artifact(DEMO).to_str().unwrap()).expect("bootstrap");
    let (s, b) = get(&st, "/v1/demo:run/policy").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let pol: serde_json::Value = serde_json::from_str(&b).unwrap();
    assert_eq!(list(&pol, "read"), ["public"], "{pol}");
    assert_eq!(list(&pol, "execute"), ["public"], "{pol}");
    assert_eq!(list(&pol, "write"), ["owner"], "{pol}");
    let _ = demo;

    // Native site.
    let store = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("build executor");
    exec.register_native_verb(
        "dn:native",
        crate::wasm_exec::NativeVerbSpec::new(
            crate::wasm_exec::VerbKind::Function,
            crate::policy::Policy::default_for("anonymous"),
        ),
        std::sync::Arc::new(|_ctx| Ok(Vec::new())),
    );
    let st = mk_state(Arc::new(exec), None, Default::default());
    let (s, b) = get(&st, "/v1/dn:native/policy").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let pol: serde_json::Value = serde_json::from_str(&b).unwrap();
    assert_eq!(list(&pol, "read"), ["public"], "{pol}");
    assert_eq!(list(&pol, "execute"), ["public"], "{pol}");
}

/// D5/D13 — discovery advertises both tokens.
#[tokio::test]
async fn discovery_advertises_private_default_and_reference_deployment() {
    for st in [fresh_state(), auth_state()] {
        let (s, body) = get(&st, "/.well-known/restact").await;
        assert_eq!(s, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        let feats = v["service"]["features"].as_array().unwrap();
        for want in ["verb-private-default", "verb-reference-deployment"] {
            assert!(feats.iter().any(|f| f == want), "missing feature {want}: {feats:?}");
        }
    }
}

/// D10 — `If-None-Match: *` on a fresh key creates (201), on an existing key is
/// 412 `precondition-failed` and leaves the verb byte-identical (code, ETag,
/// policy), even when the refused body differs.
#[tokio::test]
async fn create_only_creates_then_refuses_existing_and_changes_nothing() {
    let comp_a = component_with_no_imports();
    let comp_b = desc_component_b();
    let st = auth_state();
    let (alice, _) = alice_bob();
    let (s, _, b) = upload_hdr_as(&st, "verb=co:one", &alice, &[("if-none-match", "*")], &comp_a).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");

    let snapshot = |st: &Arc<AppState>| {
        let st = st.clone();
        let alice = alice.clone();
        async move {
            let req = Request::builder()
                .method("GET")
                .uri("/v1/co:one/code")
                .header(header::AUTHORIZATION, format!("Bearer {alice}"))
                .body(Body::empty())
                .unwrap();
            let (s, h, code) = send(&st, req).await;
            assert_eq!(s, StatusCode::OK);
            (h.get(header::ETAG).cloned(), code, policy_json_as(&st, "co:one", &alice).await)
        }
    };
    let before = snapshot(&st).await;

    let (s, _, b) = upload_hdr_as(
        &st,
        "verb=co:one&exec=public&description=changed",
        &alice,
        &[("if-none-match", "*")],
        &comp_b,
    )
    .await;
    assert_eq!(s, StatusCode::PRECONDITION_FAILED, "{b}");
    assert!(b.contains("\"restact_code\":\"precondition-failed\""), "{b}");
    assert_eq!(snapshot(&st).await, before, "a refused create-only must change nothing");
}

/// D10 — existence is decided on the canonical key (the reference host drops
/// empty segments and treats any `{name}` as the wildcard), and a native
/// default counts as existing.
#[tokio::test]
async fn create_only_matches_canonical_key_and_native_defaults() {
    let comp = component_with_no_imports();
    let store = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("build executor");
    exec.register_native_verb(
        "cn:native",
        crate::wasm_exec::NativeVerbSpec::new(
            crate::wasm_exec::VerbKind::Function,
            crate::policy::Policy {
                owner: "alice".to_string(),
                read: vec![crate::policy::Subject::Public],
                execute: vec![crate::policy::Subject::Public],
                write: vec![crate::policy::Subject::Owner],
            },
        ),
        std::sync::Arc::new(|_ctx| Ok(Vec::new())),
    );
    let st = mk_state(Arc::new(exec), Some(TEST_SECRET.to_vec()), Default::default());
    let (alice, _) = alice_bob();
    let inm = [("if-none-match", "*")];
    let (s, _, b) = upload_hdr_as(&st, "verb=cs/{id}:go", &alice, &inm, &comp).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    // A differently NAMED wildcard still reaches the registry and matches.
    let (s, _, b) = upload_hdr_as(&st, "verb=cs/{other}:go", &alice, &inm, &comp).await;
    assert_eq!(s, StatusCode::PRECONDITION_FAILED, "{b}");
    // restact#279 (ruling 110): the empty-segment spelling is refused at the edge,
    // so no second spelling of the key can exist; no spelling remains to match on.
    let (s, _, b) = upload_hdr_as(&st, "verb=cs//{x}:go", &alice, &inm, &comp).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    let (s, _, b) = upload_hdr_as(&st, "verb=cn:native", &alice, &inm, &comp).await;
    assert_eq!(s, StatusCode::PRECONDITION_FAILED, "native default exists: {b}");
}

/// D11 — authorization is decided before the precondition: a caller who could
/// not have replaced the verb gets 403, not 412.
#[tokio::test]
async fn create_only_unauthorized_caller_gets_403_not_412() {
    let comp = component_with_no_imports();
    let st = auth_state();
    let (alice, bob) = alice_bob();
    deploy_demo_as(&st, "verb=co:authz", &alice, &comp).await;
    let (s, _, b) =
        upload_hdr_as(&st, "verb=co:authz", &bob, &[("if-none-match", "*")], &comp).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
}

/// D10 — atomic: of N concurrent create-only requests for one key, exactly one
/// is 201 and the rest are 412.
#[tokio::test]
async fn create_only_is_atomic_among_concurrent_creators() {
    let comp = component_with_no_imports();
    let st = auth_state();
    let (alice, _) = alice_bob();
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let st = st.clone();
        let alice = alice.clone();
        let comp = comp.clone();
        set.spawn(async move {
            upload_hdr_as(&st, "verb=co:race", &alice, &[("if-none-match", "*")], &comp)
                .await
                .0
        });
    }
    let mut created = 0;
    let mut refused = 0;
    while let Some(r) = set.join_next().await {
        match r.unwrap() {
            StatusCode::CREATED => created += 1,
            StatusCode::PRECONDITION_FAILED => refused += 1,
            other => panic!("unexpected status {other}"),
        }
    }
    assert_eq!((created, refused), (1, 7));
}

/// D10 — no other precondition is accepted on `POST /v1/modules`: any other
/// `If-None-Match`, or any `If-Match`, is 400 invalid-input, never ignored, on
/// a fresh key (which must stay unregistered) and on an existing one (which
/// must stay unchanged). A plain POST (no precondition) replaces as before.
#[tokio::test]
async fn other_preconditions_on_post_modules_are_400() {
    let comp = component_with_no_imports();
    let st = auth_state();
    let (alice, _) = alice_bob();
    deploy_demo_as(&st, "verb=pc:exists", &alice, &comp).await;
    let before = policy_json_as(&st, "pc:exists", &alice).await;
    let cases: [(&str, &str); 4] = [
        ("if-none-match", "\"abc\""),
        ("if-none-match", "abc"),
        ("if-match", "\"abc\""),
        ("if-match", "*"),
    ];
    for (i, (k, v)) in cases.iter().enumerate() {
        let (s, _, b) = upload_hdr_as(&st, &format!("verb=pc:fresh{i}"), &alice, &[(*k, *v)], &comp).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{k}: {v} on fresh: {b}");
        assert!(b.contains("\"restact_code\":\"invalid-input\""), "{k}: {v}: {b}");
        let (s, _) = get_as(&st, &format!("/v1/pc:fresh{i}/policy"), &alice).await;
        assert_ne!(s, StatusCode::OK, "{k}: {v}: a refused upload registers nothing");

        let (s, _, b) =
            upload_hdr_as(&st, "verb=pc:exists&exec=public", &alice, &[(*k, *v)], &comp).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{k}: {v} on existing: {b}");
        assert_eq!(policy_json_as(&st, "pc:exists", &alice).await, before, "{k}: {v}");
    }
    let (s, _, b) = upload_hdr_as(&st, "verb=pc:exists", &alice, &[], &comp).await;
    assert_eq!(s, StatusCode::CREATED, "a plain replacement is unchanged: {b}");
}

// =========================================================================
// ADR-0108 D8-D12 — conditional verb management (feature token
// `verb-conditional-requests`, Task 7c)
// =========================================================================

/// Any request as a bearer principal with extra headers. Returns
/// (status, headers, body).
async fn vreq(
    state: &Arc<AppState>,
    method: &str,
    uri: &str,
    token: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (StatusCode, HeaderMap, String) {
    let mut rb = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"));
    if !body.is_empty() && !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-type")) {
        rb = rb.header(header::CONTENT_TYPE, "application/json");
    }
    for (k, v) in headers {
        rb = rb.header(*k, *v);
    }
    let (s, h, b) = send(state, rb.body(Body::from(body.to_vec())).unwrap()).await;
    (s, h, String::from_utf8_lossy(&b).to_string())
}

fn etag_of(h: &HeaderMap) -> String {
    h.get(header::ETAG)
        .unwrap_or_else(|| panic!("response carries no ETag: {h:?}"))
        .to_str()
        .unwrap()
        .to_string()
}

async fn facet_etag(state: &Arc<AppState>, verb: &str, facet: &str, token: &str) -> String {
    let (s, h, b) = vreq(state, "GET", &format!("/v1/{verb}/{facet}"), token, &[], b"").await;
    assert_eq!(s, StatusCode::OK, "GET {verb}/{facet}: {b}");
    etag_of(&h)
}

/// D12 — discovery advertises `verb-conditional-requests`, on anonymous-open
/// and auth-on hosts alike.
#[tokio::test]
async fn discovery_advertises_verb_conditional_requests() {
    for st in [fresh_state(), auth_state()] {
        let (s, body) = get(&st, "/.well-known/restact").await;
        assert_eq!(s, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        let feats = v["service"]["features"].as_array().unwrap();
        assert!(
            feats.iter().any(|f| f == "verb-conditional-requests"),
            "missing feature verb-conditional-requests: {feats:?}"
        );
    }
}

/// D8 — GET policy and GET props return an `ETag`; a successful write returns
/// the ETag of the new value, equal to the next GET's; the tag changes with the
/// facet's value and with no other facet's.
#[tokio::test]
async fn policy_and_props_validators_follow_their_own_facet() {
    let comp_a = component_with_no_imports();
    let comp_b = desc_component_b();
    let st = auth_state();
    let (alice, _) = alice_bob();
    deploy_demo_as(&st, "verb=vc:facet", &alice, &comp_a).await;

    let p0 = facet_etag(&st, "vc:facet", "policy", &alice).await;
    let r0 = facet_etag(&st, "vc:facet", "props", &alice).await;
    let c0 = facet_etag(&st, "vc:facet", "code", &alice).await;
    assert_eq!(p0, facet_etag(&st, "vc:facet", "policy", &alice).await, "stable while unchanged");

    // PUT policy: new tag returned, equals the next GET's; props and code tags untouched.
    let (s, h, b) = vreq(&st, "PUT", "/v1/vc:facet/policy", &alice, &[], br#"{"execute":"public"}"#).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
    let p1 = etag_of(&h);
    assert_ne!(p1, p0, "a policy change changes the policy tag");
    assert_eq!(p1, facet_etag(&st, "vc:facet", "policy", &alice).await);
    assert_eq!(r0, facet_etag(&st, "vc:facet", "props", &alice).await, "policy edit leaves props tag");
    assert_eq!(c0, facet_etag(&st, "vc:facet", "code", &alice).await, "policy edit leaves code tag");

    // PUT props: likewise.
    let (s, h, b) = vreq(&st, "PUT", "/v1/vc:facet/props", &alice, &[], br#"[{"name":"count","scope":"shared"}]"#).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
    let r1 = etag_of(&h);
    assert_ne!(r1, r0, "a props change changes the props tag");
    assert_eq!(r1, facet_etag(&st, "vc:facet", "props", &alice).await);
    assert_eq!(p1, facet_etag(&st, "vc:facet", "policy", &alice).await, "props edit leaves policy tag");
    assert_eq!(c0, facet_etag(&st, "vc:facet", "code", &alice).await, "props edit leaves code tag");

    // PUT code: a code publish never conflicts with a policy or props edit.
    assert_eq!(put_code_as(&st, "/v1/vc:facet/code", &alice, &comp_b).await, StatusCode::NO_CONTENT);
    assert_ne!(c0, facet_etag(&st, "vc:facet", "code", &alice).await);
    assert_eq!(p1, facet_etag(&st, "vc:facet", "policy", &alice).await, "code publish leaves policy tag");
    assert_eq!(r1, facet_etag(&st, "vc:facet", "props", &alice).await, "code publish leaves props tag");
}

/// D9 — `If-Match` on `PUT …/policy` and `PUT …/props`: a match writes, a stale
/// tag (and a weak tag) is 412 `precondition-failed` and changes nothing, `*`
/// matches an existing verb, and an absent header stays unconditional.
#[tokio::test]
async fn if_match_on_policy_and_props_puts() {
    let comp = component_with_no_imports();
    let st = auth_state();
    let (alice, _) = alice_bob();
    deploy_demo_as(&st, "verb=vc:im", &alice, &comp).await;
    for (facet, body_a, body_b, body_c) in [
        ("policy", &br#"{"execute":"public"}"#[..], &br#"{"execute":"owner"}"#[..], &br#"{"execute":"public"}"#[..]),
        (
            "props",
            &br#"[{"name":"a","scope":"shared"}]"#[..],
            &br#"[{"name":"b","scope":"shared"}]"#[..],
            &br#"[{"name":"c","scope":"shared"}]"#[..],
        ),
    ] {
        let uri = format!("/v1/vc:im/{facet}");
        let e0 = facet_etag(&st, "vc:im", facet, &alice).await;
        let before = get_as(&st, &uri, &alice).await.1;

        // Stale and weak tags: 412, nothing changes, the validator is unchanged.
        let weak = format!("W/{e0}");
        for bad in ["\"deadbeef\"", weak.as_str()] {
            let (s, _, b) = vreq(&st, "PUT", &uri, &alice, &[("if-match", bad)], body_a).await;
            assert_eq!(s, StatusCode::PRECONDITION_FAILED, "{facet} {bad}: {b}");
            assert!(b.contains("\"restact_code\":\"precondition-failed\""), "{facet}: {b}");
            assert_eq!(get_as(&st, &uri, &alice).await.1, before, "{facet}: refused PUT changed state");
            assert_eq!(facet_etag(&st, "vc:im", facet, &alice).await, e0);
        }
        // The current tag writes; the response tag is the new validator.
        let (s, h, b) = vreq(&st, "PUT", &uri, &alice, &[("if-match", &e0)], body_a).await;
        assert_eq!(s, StatusCode::NO_CONTENT, "{facet}: {b}");
        let e1 = etag_of(&h);
        assert_ne!(e1, e0, "{facet}");
        // The old tag is now stale.
        let (s, _, _) = vreq(&st, "PUT", &uri, &alice, &[("if-match", &e0)], body_b).await;
        assert_eq!(s, StatusCode::PRECONDITION_FAILED, "{facet}: used tag must be stale");
        // `*` matches an existing verb; a list containing the current tag matches.
        let (s, _, b) = vreq(&st, "PUT", &uri, &alice, &[("if-match", "*")], body_b).await;
        assert_eq!(s, StatusCode::NO_CONTENT, "{facet} *: {b}");
        let e2 = facet_etag(&st, "vc:im", facet, &alice).await;
        let list_tags = format!("\"nope\", {e2}");
        let (s, _, b) = vreq(&st, "PUT", &uri, &alice, &[("if-match", &list_tags)], body_c).await;
        assert_eq!(s, StatusCode::NO_CONTENT, "{facet} list: {b}");
        // Absent If-Match is unconditional (backward compatible).
        let (s, _, b) = vreq(&st, "PUT", &uri, &alice, &[], body_a).await;
        assert_eq!(s, StatusCode::NO_CONTENT, "{facet} absent: {b}");
    }
}

/// Ruling 15 / D14 — a partial `PUT …/policy` under `If-Match` keeps the
/// actions it omits (and the owner), exactly as without the header.
#[tokio::test]
async fn partial_policy_put_with_if_match_keeps_omitted_actions() {
    let comp = component_with_no_imports();
    let st = auth_state();
    let (alice, _) = alice_bob();
    deploy_demo_as(&st, "verb=vc:keep&exec=public", &alice, &comp).await;
    let (s, _, b) = vreq(&st, "PUT", "/v1/vc:keep/policy", &alice, &[], br#"{"write":["owner","sub:bob"]}"#).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
    let before = policy_json_as(&st, "vc:keep", &alice).await;
    let e = facet_etag(&st, "vc:keep", "policy", &alice).await;
    let (s, _, b) = vreq(&st, "PUT", "/v1/vc:keep/policy", &alice, &[("if-match", &e)], br#"{"execute":"owner"}"#).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
    let after = policy_json_as(&st, "vc:keep", &alice).await;
    assert_eq!(list(&after, "execute"), ["owner"], "{after}");
    for kept in ["read", "write"] {
        assert_eq!(list(&after, kept), list(&before, kept), "{kept} must survive a partial PUT: {after}");
    }
    assert_eq!(after["owner"], before["owner"]);
}

/// D9 — `If-Match` on `DELETE …/code` compares the code validator: a stale tag
/// is 412 and the verb survives; the current tag (and `*`) deletes; an absent
/// header is unconditional.
#[tokio::test]
async fn if_match_on_delete_code() {
    let comp = component_with_no_imports();
    let st = auth_state();
    let (alice, _) = alice_bob();
    for v in ["vc:del1", "vc:del2", "vc:del3"] {
        deploy_demo_as(&st, &format!("verb={v}"), &alice, &comp).await;
    }
    // Stale: 412, still there, same tag.
    let e = facet_etag(&st, "vc:del1", "code", &alice).await;
    let (s, _, b) = vreq(&st, "DELETE", "/v1/vc:del1/code", &alice, &[("if-match", "\"deadbeef\"")], b"").await;
    assert_eq!(s, StatusCode::PRECONDITION_FAILED, "{b}");
    assert!(b.contains("\"restact_code\":\"precondition-failed\""), "{b}");
    assert_eq!(facet_etag(&st, "vc:del1", "code", &alice).await, e, "a refused DELETE must leave the verb");
    // A policy-only change does not stale the code tag (facets are independent).
    let (s, _, _) = vreq(&st, "PUT", "/v1/vc:del1/policy", &alice, &[], br#"{"execute":"public"}"#).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _, b) = vreq(&st, "DELETE", "/v1/vc:del1/code", &alice, &[("if-match", &e)], b"").await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
    let (s, _) = get_as(&st, "/v1/vc:del1/code", &alice).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    // `*` on an existing verb deletes.
    let (s, _, b) = vreq(&st, "DELETE", "/v1/vc:del2/code", &alice, &[("if-match", "*")], b"").await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
    // Absent: unconditional.
    assert_eq!(delete_as(&st, "/v1/vc:del3/code", &alice).await, StatusCode::NO_CONTENT);
}

/// D9 — `If-Match` on `POST …/rollback` is compared against the code validator
/// of the CURRENT head (the version being superseded), independent of the
/// body's expected echo (which names the target).
#[tokio::test]
async fn if_match_on_rollback_compares_the_current_head() {
    let comp_a = component_with_no_imports();
    let comp_b = desc_component_b();
    let sha_a = crate::store::sha256_hex(&comp_a);
    let sha_b = crate::store::sha256_hex(&comp_b);
    let st = auth_state();
    let (alice, _) = alice_bob();
    let body = serde_json::json!({ "sha256": sha_a }).to_string();
    let setup = |v: &'static str| {
        let st = st.clone();
        let alice = alice.clone();
        let (a, b) = (comp_a.clone(), comp_b.clone());
        async move {
            deploy_demo_as(&st, &format!("verb={v}"), &alice, &a).await;
            assert_eq!(put_code_as(&st, &format!("/v1/{v}/code"), &alice, &b).await, StatusCode::NO_CONTENT);
        }
    };

    setup("vc:rb1").await;
    let head = facet_etag(&st, "vc:rb1", "code", &alice).await;
    assert_eq!(head, format!("\"{sha_b}\""), "head is comp B");
    // Stale tag, and the TARGET's tag (not the head's): both 412, head unchanged.
    for bad in ["\"deadbeef\"".to_string(), format!("\"{sha_a}\"")] {
        let (s, _, b) = vreq(&st, "POST", "/v1/vc:rb1/rollback", &alice, &[("if-match", &bad)], body.as_bytes()).await;
        assert_eq!(s, StatusCode::PRECONDITION_FAILED, "{bad}: {b}");
        assert!(b.contains("\"restact_code\":\"precondition-failed\""), "{b}");
        assert_eq!(facet_etag(&st, "vc:rb1", "code", &alice).await, head, "refused rollback must not move head");
    }
    // The head's tag rolls back.
    let (s, _, b) = vreq(&st, "POST", "/v1/vc:rb1/rollback", &alice, &[("if-match", &head)], body.as_bytes()).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
    assert_eq!(facet_etag(&st, "vc:rb1", "code", &alice).await, format!("\"{sha_a}\""));

    // Absent: unconditional.
    setup("vc:rb2").await;
    let (s, _, b) = vreq(&st, "POST", "/v1/vc:rb2/rollback", &alice, &[], body.as_bytes()).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
}

/// D11 — authentication/authorization are decided before the precondition: a
/// caller with no authority gets 403 (not 412) with a stale tag, on every
/// conditional write, and learns nothing from a matching one either.
#[tokio::test]
async fn unauthorized_caller_with_stale_tag_gets_403_not_412() {
    let comp = component_with_no_imports();
    let st = auth_state();
    let (alice, bob) = alice_bob();
    deploy_demo_as(&st, "verb=vc:authz", &alice, &comp).await;
    let stale = [("if-match", "\"deadbeef\"")];
    for (m, uri, body) in [
        ("PUT", "/v1/vc:authz/policy", &br#"{"execute":"public"}"#[..]),
        ("PUT", "/v1/vc:authz/props", &br#"[]"#[..]),
        ("DELETE", "/v1/vc:authz/code", &b""[..]),
        ("POST", "/v1/vc:authz/rollback", &br#"{"sha256":"00"}"#[..]),
    ] {
        let (s, _, b) = vreq(&st, m, uri, &bob, &stale, body).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{m} {uri}: {b}");
    }
    let e = facet_etag(&st, "vc:authz", "policy", &alice).await;
    let (s, _, b) = vreq(&st, "PUT", "/v1/vc:authz/policy", &bob, &[("if-match", &e)], br#"{"execute":"public"}"#).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "a matching tag does not unlock authority: {b}");
}

/// D11 — conditional writers to one facet are serialized: of N concurrent
/// `PUT …/policy` carrying the same tag, exactly one succeeds and the rest 412.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_if_match_policy_puts_admit_exactly_one() {
    let comp = component_with_no_imports();
    let st = auth_state();
    let (alice, _) = alice_bob();
    deploy_demo_as(&st, "verb=vc:cas", &alice, &comp).await;
    let e = facet_etag(&st, "vc:cas", "policy", &alice).await;
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let (st, alice, e) = (st.clone(), alice.clone(), e.clone());
        set.spawn(async move {
            vreq(&st, "PUT", "/v1/vc:cas/policy", &alice, &[("if-match", &e)], br#"{"execute":"public"}"#).await.0
        });
    }
    let (mut ok, mut refused) = (0, 0);
    while let Some(r) = set.join_next().await {
        match r.unwrap() {
            StatusCode::NO_CONTENT => ok += 1,
            StatusCode::PRECONDITION_FAILED => refused += 1,
            other => panic!("unexpected status {other}"),
        }
    }
    assert_eq!((ok, refused), (1, 7));
}

/// Iterations of the R1 probe per branch. Bounded; the reviewer's probe lost
/// the narrowing in 9 of 40 on the pre-7c code.
const R1_ITERATIONS: usize = 40;

/// One R1 run set. `grantee` selects the writer racing the `PUT …/policy`:
/// the owner (re-upload keeps the policy) or a write-grantee (ADR-0060 D2
/// non-owner replacement keeps the policy verbatim). Returns the iterations in
/// which BOTH calls succeeded yet the narrowing (`execute:[owner]`) or the
/// grantee's write grant was lost.
async fn r1_lost_narrowings(grantee: bool, comp: Vec<u8>) -> (usize, usize) {
    let st = auth_state();
    let (alice, bob) = alice_bob();
    let (mut both_ok, mut lost) = (0usize, 0usize);
    for i in 0..R1_ITERATIONS {
        let verb = format!("r1:{}{i}", if grantee { "g" } else { "o" });
        deploy_demo_as(&st, &format!("verb={verb}&exec=public"), &alice, &comp).await;
        if grantee {
            let (s, _, b) = vreq(&st, "PUT", &format!("/v1/{verb}/policy"), &alice, &[], br#"{"write":["owner","sub:bob"]}"#).await;
            assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
        }
        let uploader = if grantee { bob.clone() } else { alice.clone() };
        let up = {
            let (st, comp, verb) = (st.clone(), comp.clone(), verb.clone());
            tokio::spawn(async move {
                upload_hdr_as(&st, &format!("verb={verb}"), &uploader, &[], &comp).await.0
            })
        };
        let put = {
            let (st, alice, verb) = (st.clone(), alice.clone(), verb.clone());
            let stagger = (i % 20) as u64;
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(stagger)).await;
                vreq(&st, "PUT", &format!("/v1/{verb}/policy"), &alice, &[], br#"{"execute":"owner"}"#).await.0
            })
        };
        let (us, ps) = (up.await.unwrap(), put.await.unwrap());
        if us == StatusCode::CREATED && ps == StatusCode::NO_CONTENT {
            both_ok += 1;
            let pol = policy_json_as(&st, &verb, &alice).await;
            let narrowed = list(&pol, "execute") == ["owner"];
            let grant_kept = !grantee || list(&pol, "write").contains(&"sub:bob".to_string());
            if !(narrowed && grant_kept) {
                lost += 1;
            }
        }
    }
    eprintln!("R1 grantee={grantee}: lost {lost}/{R1_ITERATIONS} (both succeeded in {both_ok})");
    (both_ok, lost)
}

/// R1 (Task 7 review) — a concurrent `PUT …/policy` against an owner re-upload
/// must never lose the narrowing: whenever both calls succeed, `execute` ends
/// `["owner"]`, whichever order they serialized in.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r1_policy_put_survives_concurrent_owner_reupload() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let (both_ok, lost) = r1_lost_narrowings(false, demo).await;
    assert!(both_ok > 0, "the race never produced two successes; the probe is vacuous");
    assert_eq!(lost, 0, "{lost}/{R1_ITERATIONS} runs lost the narrowing");
}

/// R1 — the same invariant on the write-grantee branch (ADR-0060 D2 keeps the
/// policy verbatim): neither the narrowing nor the grant may be overwritten by
/// the replacement's stale copy.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r1_policy_put_survives_concurrent_grantee_reupload() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let (both_ok, lost) = r1_lost_narrowings(true, demo).await;
    assert!(both_ok > 0, "the race never produced two successes; the probe is vacuous");
    assert_eq!(lost, 0, "{lost}/{R1_ITERATIONS} runs lost the narrowing or the grant");
}

// =========================================================================
// Task 7c fix round 1 (review F1, M2, M3, M5)
// =========================================================================

/// A bearer request carrying raw header BYTES (so a non-visible-ASCII value can
/// be sent). Returns (status, headers, body).
async fn vreq_raw(
    state: &Arc<AppState>,
    method: &str,
    uri: &str,
    token: &str,
    raw_headers: &[(&str, &[u8])],
    ctype: &str,
    body: &[u8],
) -> (StatusCode, HeaderMap, String) {
    let mut rb = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, ctype);
    for (k, v) in raw_headers {
        rb = rb.header(*k, axum::http::HeaderValue::from_bytes(v).unwrap());
    }
    let (s, h, b) = send(state, rb.body(Body::from(body.to_vec())).unwrap()).await;
    (s, h, String::from_utf8_lossy(&b).to_string())
}

/// F1 — the property-write lock key is the request's OWN key. A `PUT …/policy`
/// at a concrete instance of a wildcard definition (it shadow-writes a
/// registration at the instance key) races a fresh `POST /v1/modules` to that
/// same instance key by another principal. In any serial order exactly one is
/// refused: PUT-then-POST is 204/403, POST-then-PUT is 201/403. A lost update
/// shows as 201/204. `upload_spelling` names the instance key by a different
/// spelling (empty segment) to pin that the lock key is canonical (M1e).
async fn instance_path_put_vs_post(upload_spelling: fn(usize) -> String) {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let comp_a = component_with_no_imports();
    let st = auth_state();
    let (alice, bob) = alice_bob();
    let mut pairs: std::collections::BTreeMap<(u16, u16), usize> = Default::default();
    for i in 0..R1_ITERATIONS {
        deploy_demo_as(&st, &format!("verb=pi{i}/{{id}}:act&exec=public"), &alice, &comp_a).await;
        let up = {
            let (st, demo, bob) = (st.clone(), demo.clone(), bob.clone());
            let q = format!("verb={}", upload_spelling(i));
            tokio::spawn(async move { upload_hdr_as(&st, &q, &bob, &[], &demo).await.0 })
        };
        let put = {
            let (st, alice) = (st.clone(), alice.clone());
            let stagger = (i % 20) as u64;
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(stagger)).await;
                vreq(&st, "PUT", &format!("/v1/pi{i}/7:act/policy"), &alice, &[], br#"{"execute":"owner"}"#)
                    .await
                    .0
            })
        };
        let (us, ps) = (up.await.unwrap(), put.await.unwrap());
        *pairs.entry((us.as_u16(), ps.as_u16())).or_default() += 1;
    }
    eprintln!("instance PUT-vs-POST pairs: {pairs:?}");
    for ((us, ps), n) in &pairs {
        assert!(
            matches!((*us, *ps), (201, 403) | (403, 204)),
            "{n} runs ended upload={us} put={ps}: a write was acknowledged and lost (exactly one must be refused)"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn instance_path_policy_put_serializes_with_concurrent_post_to_the_same_key() {
    instance_path_put_vs_post(|i| format!("pi{i}/7:act")).await;
}

/// M1e — the original race named the key with an empty segment. That spelling is
/// now refused at the edge (restact#279), so this pins the 400.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lock_key_is_canonical_across_spellings() {
    // restact#279 (ruling 110): the empty-segment spelling can no longer reach the
    // lock -- it is refused at the edge. A differently named wildcard segment still
    // reaches the registry and maps to the same lock key (`canonical_verb_key`'s
    // `{name}` -> `{}`); that mapping is not pinned here.
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state();
    let (_, bob) = alice_bob();
    let (s, _, b) = upload_hdr_as(&st, "verb=pi0//7:act", &bob, &[], &demo).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
}

/// M2 — an `If-Match`/`If-None-Match` that is not visible ASCII fails closed
/// (400), never reads as absent and falls through to an unconditional write.
#[tokio::test]
async fn undecodable_precondition_headers_are_400_and_change_nothing() {
    let comp = component_with_no_imports();
    let st = auth_state();
    let (alice, _) = alice_bob();
    deploy_demo_as(&st, "verb=vc:obs", &alice, &comp).await;
    let before_policy = policy_json_as(&st, "vc:obs", &alice).await;
    let before_code = facet_etag(&st, "vc:obs", "code", &alice).await;
    let bad: &[u8] = b"\"\xff\"";
    for (m, uri, ctype, body) in [
        ("PUT", "/v1/vc:obs/policy", "application/json", &br#"{"execute":"public"}"#[..]),
        ("PUT", "/v1/vc:obs/props", "application/json", &br#"[]"#[..]),
        ("DELETE", "/v1/vc:obs/code", "application/json", &b""[..]),
        ("POST", "/v1/vc:obs/rollback", "application/json", &br#"{"sha256":"00"}"#[..]),
        ("PUT", "/v1/vc:obs/code", "application/wasm", &comp[..]),
    ] {
        let (s, _, b) = vreq_raw(&st, m, uri, &alice, &[("if-match", bad)], ctype, body).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{m} {uri}: {b}");
        assert!(b.contains("\"restact_code\":\"invalid-input\""), "{m} {uri}: {b}");
    }
    assert_eq!(policy_json_as(&st, "vc:obs", &alice).await, before_policy);
    assert_eq!(facet_etag(&st, "vc:obs", "code", &alice).await, before_code, "verb must survive");
    // POST /v1/modules: either header, over an existing verb, is 400 and replaces nothing.
    for name in ["if-none-match", "if-match"] {
        let (s, _, b) = vreq_raw(
            &st,
            "POST",
            "/v1/modules?verb=vc:obs&exec=public",
            &alice,
            &[(name, bad)],
            "application/wasm",
            &comp,
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{name}: {b}");
        assert_eq!(policy_json_as(&st, "vc:obs", &alice).await, before_policy, "{name}");
    }
}

/// Task 7c N2 — D11: authorization precedes the precondition's syntax check. A
/// non-owner who sends an undecodable `If-Match` on a gated verb-property write gets
/// the authorization refusal (403), never the 400, and nothing changes. (Hoisting the
/// 400 above `deny()` kept every other filter test green; this pins the order.)
#[tokio::test]
async fn undecodable_precondition_from_non_owner_is_403_not_400() {
    let comp = component_with_no_imports();
    let st = auth_state();
    let (alice, bob) = alice_bob();
    deploy_demo_as(&st, "verb=vc:obs403", &alice, &comp).await;
    let before_policy = policy_json_as(&st, "vc:obs403", &alice).await;
    let before_code = facet_etag(&st, "vc:obs403", "code", &alice).await;
    let bad: &[u8] = b"\"\xff\"";
    for (m, uri, ctype, body) in [
        ("PUT", "/v1/vc:obs403/policy", "application/json", &br#"{"execute":"public"}"#[..]),
        ("PUT", "/v1/vc:obs403/props", "application/json", &br#"[]"#[..]),
        ("DELETE", "/v1/vc:obs403/code", "application/json", &b""[..]),
        ("POST", "/v1/vc:obs403/rollback", "application/json", &br#"{"sha256":"00"}"#[..]),
        ("PUT", "/v1/vc:obs403/code", "application/wasm", &comp[..]),
    ] {
        let (s, _, b) = vreq_raw(&st, m, uri, &bob, &[("if-match", bad)], ctype, body).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{m} {uri}: a non-owner is refused before the header is parsed: {b}");
    }
    assert_eq!(policy_json_as(&st, "vc:obs403", &alice).await, before_policy);
    assert_eq!(facet_etag(&st, "vc:obs403", "code", &alice).await, before_code);
}

/// M3 — the 204s of `PUT …/policy` and `PUT …/props` carry the new `ETag` and no
/// `Content-Type` header at all (not an empty one).
#[tokio::test]
async fn policy_and_props_put_204_have_no_content_type() {
    let comp = component_with_no_imports();
    let st = auth_state();
    let (alice, _) = alice_bob();
    deploy_demo_as(&st, "verb=vc:ct", &alice, &comp).await;
    for (facet, body) in [("policy", &br#"{"execute":"public"}"#[..]), ("props", &br#"[]"#[..])] {
        let (s, h, b) = vreq(&st, "PUT", &format!("/v1/vc:ct/{facet}"), &alice, &[], body).await;
        assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
        assert!(h.get(header::ETAG).is_some(), "{facet}: ETag");
        assert!(h.get(header::CONTENT_TYPE).is_none(), "{facet}: {h:?}");
    }
}

/// M5 / D11 — a bad precondition on `POST /v1/modules` is decided only AFTER
/// authorization: a caller with no write authority over an existing verb gets
/// 403, not 400, whichever bad header they send.
#[tokio::test]
async fn bad_post_modules_precondition_is_400_only_after_authorization() {
    let comp = component_with_no_imports();
    let st = auth_state();
    let (alice, bob) = alice_bob();
    deploy_demo_as(&st, "verb=vc:late400", &alice, &comp).await;
    for (k, v) in [("if-match", "\"x\""), ("if-none-match", "\"x\"")] {
        let (s, _, b) = upload_hdr_as(&st, "verb=vc:late400", &bob, &[(k, v)], &comp).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{k}: {b}");
    }
}

/// M5 / D11 — the object-binding gate is decided before a precondition: under
/// `strict`, a write-granted caller who does not own the ancestor object is
/// refused by the gate (not 412) on a create-only POST to an existing verb.
#[tokio::test]
async fn object_binding_gate_precedes_create_only_precondition() {
    let comp = component_with_no_imports();
    let st = auth_state_bound(crate::policy::ObjectBinding::Strict);
    let (alice, bob) = alice_bob();
    let put_obj = Request::builder()
        .method("PUT")
        .uri("/v1/sgate")
        .header(header::AUTHORIZATION, format!("Bearer {alice}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(&br#"{"k":"v"}"#[..]))
        .unwrap();
    assert_eq!(send(&st, put_obj).await.0, StatusCode::NO_CONTENT);
    deploy_demo_as(&st, "verb=sgate:v", &alice, &comp).await;
    let (s, _, b) = vreq(&st, "PUT", "/v1/sgate:v/policy", &alice, &[], br#"{"write":"public"}"#).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
    let (s, _, b) = upload_hdr_as(&st, "verb=sgate:v", &bob, &[("if-none-match", "*")], &comp).await;
    assert!(
        s == StatusCode::CONFLICT || s == StatusCode::FORBIDDEN,
        "the binding gate (409/403) decides before the 412: got {s}: {b}"
    );
}

/// M5 / D10 — create-only asks about the EXACT key: a fresh instance key of an
/// existing wildcard definition is created (201), not refused by an ancestor walk.
#[tokio::test]
async fn create_only_checks_the_exact_key_not_an_ancestor() {
    let comp = component_with_no_imports();
    let st = auth_state();
    let (alice, _) = alice_bob();
    deploy_demo_as(&st, "verb=ca/{id}:go", &alice, &comp).await;
    let (s, _, b) = upload_hdr_as(&st, "verb=ca/7:go", &alice, &[("if-none-match", "*")], &comp).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, _, b) = upload_hdr_as(&st, "verb=ca/7:go", &alice, &[("if-none-match", "*")], &comp).await;
    assert_eq!(s, StatusCode::PRECONDITION_FAILED, "{b}");
}

// ADR-0110: verb subscriptions are read-gated, at registration and at every
// delivery (feature `verb-subscriptions-read-gate`).
//
// Registration is driven through the real router; delivery through the
// `deliver_event` seam with synthetic events (the loops are thin wrappers
// over it, exactly as `schedules_and_subscriptions_register_and_fire`).
// "Counter unchanged" on bob's `bobw:mark` target is the proof a delivery
// did not invoke it.
// =========================================================================

/// A JS-runner state for the read-gate tests: HS256 auth, optionally with
/// prefix-policy inheritance (ADR-0062), a fresh `RegState` with the given
/// per-owner subscription cap and min gap. `None` (a visible skip) when the runner artifact is absent, unless
/// `RESTACT_REQUIRE_JS=1` (a missing artifact must then be a hard failure,
/// never a silent green).
fn rg_state_full(
    inherit: bool,
    max_subs: usize,
    gap_ms: u64,
    max_calls: Option<u64>,
) -> Option<Arc<AppState>> {
    if !artifact(JS_RUNNER).exists() {
        require_js_or_skip("js-runner unavailable (ADR-0110 read-gate tests)");
        return None;
    }
    let store = Arc::new(MemStore::new());
    let mut exec = WasmtimeExecutor::new(store).expect("exec");
    if inherit {
        exec.set_policy_inheritance(true);
    }
    if max_calls.is_some() {
        exec.set_quotas(None, max_calls);
    }
    // Production wires ONE bus into both the executor (lifecycle auto-publish)
    // and `AppState`; `mk_state` gives `AppState` a separate one, so a test that
    // taps the bus (D4/D5) must share the executor's, exactly as `lib.rs` does.
    let bus = exec.event_bus();
    let mut st = mk_state(
        Arc::new(exec),
        Some(TEST_SECRET.to_vec()),
        Default::default(),
    );
    crate::bootstrap::bootstrap_js_runner(&st, artifact(JS_RUNNER).to_str().unwrap());
    {
        // Single owner here (bootstrap took no second ref).
        let s = Arc::get_mut(&mut st).expect("sole owner");
        s.event_bus = bus;
        if inherit {
            // Flip the discovery-advert flag to match the executor seam (the
            // `auth_state_inherit` idiom).
            s.policy_inheritance = true;
        }
    }
    Some(with_regs(
        st,
        Arc::new(crate::registrations::RegState::new(
            Arc::new(MemStore::new()),
            true,
            10,
            32,
            max_subs,
            gap_ms,
        )),
    ))
}

/// Gap 0 and the default cap: every delivery the gate admits fires.
fn rg_state(inherit: bool) -> Option<Arc<AppState>> {
    rg_state_full(inherit, 32, 0, None)
}

/// `js_auth_inherit_state`: `js_auth_state` plus prefix-policy inheritance.
fn js_auth_inherit_state() -> Option<Arc<AppState>> {
    rg_state_full(true, 32, 10, None)
}

const RG_MARK_SRC: &str = r#"function invoke(i){ var n=Number(obj.get("n")||"0")+1; obj.set("n",String(n)); return String(n); }"#;

fn rg_tokens() -> (String, String, String, String) {
    (
        mint(r#"{"sub":"alice","exp":9999999999}"#),
        mint(r#"{"sub":"bob","exp":9999999999}"#),
        mint(r#"{"sub":"carol","exp":9999999999}"#),
        mint(r#"{"sub":"bob","groups":["auditors"],"exp":9999999999}"#),
    )
}

/// Upload the counting action `route` (bound object = the route's object) as `who`.
async fn rg_upload_mark(st: &Arc<AppState>, route: &str, extra: &str, who: &str) {
    let (s, b) = upload_src_as(
        st,
        &format!("verb={route}&kind=action{extra}&lang=text/javascript"),
        who,
        "text/javascript",
        RG_MARK_SRC,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
}

/// PUT `{"v":"<tag>"[, "$policy": policy]}` as `who`; asserts 204.
async fn rg_put(st: &Arc<AppState>, path: &str, who: &str, tag: &str, policy: Option<&str>) {
    let body = match policy {
        Some(p) => format!(r#"{{"v":"{tag}","$policy":{p}}}"#),
        None => format!(r#"{{"v":"{tag}"}}"#),
    };
    let s = put_json_as(st, &format!("/v1/{path}"), who, body.as_bytes()).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "PUT {path}");
}

/// The counter `n` on `/v1/<path>` as `who` (0 when absent).
async fn rg_n(st: &Arc<AppState>, path: &str, who: &str) -> u64 {
    let (s, b) = get_as(st, &format!("/v1/{path}"), who).await;
    if s != StatusCode::OK {
        return 0;
    }
    let v: serde_json::Value = serde_json::from_str(&b).unwrap();
    match &v["n"] {
        serde_json::Value::String(x) => x.parse().unwrap_or(0),
        serde_json::Value::Number(x) => x.as_u64().unwrap_or(0),
        _ => 0,
    }
}

async fn rg_subscribe(
    st: &Arc<AppState>,
    who: &str,
    topic: &str,
    target: &str,
    event: Option<&str>,
) -> (StatusCode, String) {
    let body = match event {
        Some(e) => format!(r#"{{"topic":"{topic}","target":"{target}","event":"{e}"}}"#),
        None => format!(r#"{{"topic":"{topic}","target":"{target}"}}"#),
    };
    post_as(st, "/v1/subscriptions", who, body.as_bytes()).await
}

fn rg_event(topic: &str, name: &str, seq: u64) -> crate::events::Event {
    crate::events::Event {
        seq,
        topic: topic.into(),
        name: name.into(),
        data: r#"{"object":"alice/secret","subject":"alice","m":"RG-CONTENT-7f3a"}"#.into(),
        ..Default::default()
    }
}

fn rg_live_len(st: &Arc<AppState>) -> usize {
    st.regs.live.read().unwrap().len()
}

fn rg_problem(body: &str) -> serde_json::Value {
    serde_json::from_str(body).unwrap_or_else(|e| panic!("not a problem document ({e}): {body}"))
}

/// Insert a subscription record the way a pre-gate host would have created it
/// (ADR-0110 D4): straight into the live registry, no gate.
fn rg_insert_pre_gate(
    st: &Arc<AppState>,
    id: &str,
    owner: &str,
    target: &str,
    topic: &str,
    event: Option<&str>,
) {
    let rec = crate::store::RegistrationRecord {
        id: id.into(),
        kind: "subscription".into(),
        owner: owner.into(),
        target: target.into(),
        interval_seconds: None,
        topic: Some(topic.into()),
        event: event.map(String::from),
        created_at_unix: crate::store::now_unix(),
        last_fired_unix: crate::store::now_unix(),
        grant: None,
    };
    st.regs.live.write().unwrap().insert(id.into(), rec);
}

const RG_OWNER_ONLY: &str = r#"{"read":["owner"]}"#;
const RG_OWNER_BOB: &str = r#"{"read":["owner","sub:bob"]}"#;

// ---- registration gate ---------------------------------------------------

/// R1: bob has no read on alice's object, so his `GET` and SSE subscribe are
/// `404` -- and so is his verb-subscription registration, creating no record.
#[tokio::test]
async fn sub_registration_on_unreadable_topic_is_404_like_get_and_sse() {
    let Some(st) = rg_state(false) else { return };
    let (alice, bob, _, _) = rg_tokens();
    rg_put(&st, "alice/secret", &alice, "s", Some(RG_OWNER_ONLY)).await;
    rg_upload_mark(&st, "bobw:mark", "", &bob).await;

    // Controls: the existing refusals the registration must match.
    let (s, _) = get_as(&st, "/v1/alice/secret", &bob).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "control: GET");
    let sse = Request::builder()
        .method("GET")
        .uri("/v1/alice/secret")
        .header(header::ACCEPT, "text/event-stream")
        .header(header::AUTHORIZATION, format!("Bearer {bob}"))
        .body(Body::empty())
        .unwrap();
    let (s, _, _) = send(&st, sse).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "control: SSE subscribe");

    let before = rg_live_len(&st);
    let (s, b) = rg_subscribe(&st, &bob, "alice/secret", "bobw:mark", None).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "registration on an unreadable topic: {b}");
    let p = rg_problem(&b);
    assert_eq!(p["restact_code"], "not-found", "{b}");
    assert!(
        p["detail"].as_str().unwrap_or("").contains("no readable topic at 'alice/secret'"),
        "{b}"
    );
    assert_eq!(rg_live_len(&st), before, "a refused registration creates no record");
    let (_, list) = get_as(&st, "/v1/subscriptions", &bob).await;
    assert!(!list.contains("alice/secret"), "not listed: {list}");
}

/// R2: no new existence oracle -- an unreadable topic and an absent one are
/// refused identically.
#[tokio::test]
async fn sub_registration_404_is_identical_for_absent_and_unreadable() {
    let Some(st) = rg_state(false) else { return };
    let (alice, bob, _, _) = rg_tokens();
    rg_put(&st, "alice/secret", &alice, "s", Some(RG_OWNER_ONLY)).await;
    rg_upload_mark(&st, "bobw:mark", "", &bob).await;

    let (s1, b1) = rg_subscribe(&st, &bob, "alice/secret", "bobw:mark", None).await;
    let (s2, b2) = rg_subscribe(&st, &bob, "alice/never", "bobw:mark", None).await;
    assert_eq!(s1, StatusCode::NOT_FOUND, "unreadable: {b1}");
    assert_eq!(s2, StatusCode::NOT_FOUND, "absent: {b2}");
    let (p1, p2) = (rg_problem(&b1), rg_problem(&b2));
    assert_eq!(p1["restact_code"], p2["restact_code"]);
    assert_eq!(p1["type"], p2["type"]);
    let d1 = p1["detail"].as_str().unwrap().replace("alice/secret", "<P>");
    let d2 = p2["detail"].as_str().unwrap().replace("alice/never", "<P>");
    assert_eq!(d1, d2, "detail identical once the path is substituted");
}

/// R3: a topic must exist to be subscribed to -- even for its future owner.
#[tokio::test]
async fn sub_registration_on_absent_topic_is_404_even_for_its_future_owner() {
    let Some(st) = rg_state(false) else { return };
    let (alice, _, _, _) = rg_tokens();
    rg_upload_mark(&st, "alicew:mark", "", &alice).await;

    let (s, b) = rg_subscribe(&st, &alice, "alice/notyet", "alicew:mark", None).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "absent topic: {b}");
    assert_eq!(rg_live_len(&st), 0);

    let s = put_json_as(&st, "/v1/alice/notyet", &alice, b"{}").await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, b) = rg_subscribe(&st, &alice, "alice/notyet", "alicew:mark", None).await;
    assert_eq!(s, StatusCode::CREATED, "once created it registers: {b}");
}

/// R4 (green today): the gate does not over-refuse a readable topic.
#[tokio::test]
async fn sub_registration_on_readable_topic_succeeds() {
    let Some(st) = rg_state(false) else { return };
    let (alice, bob, _, _) = rg_tokens();
    rg_put(&st, "alice/shared", &alice, "s", Some(RG_OWNER_BOB)).await;
    rg_upload_mark(&st, "bobw:mark", "", &bob).await;
    let (s, b) = rg_subscribe(&st, &bob, "alice/shared", "bobw:mark", None).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    assert_eq!(rg_problem(&b)["owner"], "bob", "{b}");
}

/// R5: a requester who can read only through a `group:` matcher gets an honest
/// `403` -- the subject-only registrant could never receive a delivery.
#[tokio::test]
async fn sub_registration_refuses_attenuated_registrant_403() {
    let Some(st) = rg_state(false) else { return };
    let (alice, _, _, bobg) = rg_tokens();
    rg_put(
        &st,
        "alice/audit",
        &alice,
        "s",
        Some(r#"{"read":["owner","group:auditors"]}"#),
    )
    .await;
    rg_upload_mark(&st, "bobw:mark", "", &bobg).await;

    let (s, b) = get_as(&st, "/v1/alice/audit", &bobg).await;
    assert_eq!(s, StatusCode::OK, "control: the group token reads it: {b}");
    let before = rg_live_len(&st);
    let (s, b) = rg_subscribe(&st, &bobg, "alice/audit", "bobw:mark", None).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
    let p = rg_problem(&b);
    assert_eq!(p["restact_code"], "forbidden", "{b}");
    assert!(
        p["detail"].as_str().unwrap_or("").contains("subject-only"),
        "the detail names the attenuation: {b}"
    );
    assert_eq!(rg_live_len(&st), before, "no record created");
}

/// R6: the gate resolves the EFFECTIVE policy -- an anchor's inherited grant
/// admits a descendant; the descendant's own `$policy` overrides it.
#[tokio::test]
async fn sub_registration_honours_inherited_anchor_and_own_policy_opt_out() {
    let Some(st) = js_auth_inherit_state() else { return };
    let (alice, bob, _, _) = rg_tokens();
    let anchor = r#"{"inherit":true,"read":["owner","sub:bob"],"write":["owner"],"delete":["owner"]}"#;
    rg_put(&st, "alicews", &alice, "a", Some(anchor)).await;
    assert_eq!(
        put_json_as(&st, "/v1/alicews/doc", &alice, b"{}").await,
        StatusCode::NO_CONTENT
    );
    rg_put(&st, "alicews/private", &alice, "p", Some(RG_OWNER_ONLY)).await;
    rg_upload_mark(&st, "bobw:mark", "", &bob).await;

    let (s, b) = rg_subscribe(&st, &bob, "alicews/doc", "bobw:mark", None).await;
    assert_eq!(s, StatusCode::CREATED, "inherited grant admits bob: {b}");
    let before = rg_live_len(&st);
    let (s, b) = rg_subscribe(&st, &bob, "alicews/private", "bobw:mark", None).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "own $policy opts out of the anchor: {b}");
    assert_eq!(rg_live_len(&st), before);
}

/// R7: the gate sits after the target checks and BEFORE the cap.
#[tokio::test]
async fn sub_registration_gate_order_target_first_then_topic_then_cap() {
    let Some(st) = rg_state_full(false, 1, 0, None) else { return };
    let (alice, bob, _, _) = rg_tokens();
    rg_put(&st, "alice/secret", &alice, "s", Some(RG_OWNER_ONLY)).await;
    rg_put(&st, "alice/shared", &alice, "s", Some(RG_OWNER_BOB)).await;
    rg_put(&st, "alice/shared2", &alice, "s", Some(RG_OWNER_BOB)).await;
    rg_upload_mark(&st, "bobw:mark", "", &bob).await;
    let (s, b) = upload_src_as(
        &st,
        "verb=bobw:peek&kind=function&lang=text/javascript",
        &bob,
        "text/javascript",
        r#"function invoke(i){ return "f"; }"#,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = rg_subscribe(&st, &bob, "alice/shared", "bobw:mark", None).await;
    assert_eq!(s, StatusCode::CREATED, "bob now holds his one subscription: {b}");

    let (s, b) = rg_subscribe(&st, &bob, "alice/secret", "bobw:peek", None).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "(a) the target check still comes first: {b}");
    let (s, b) = rg_subscribe(&st, &bob, "alice/secret", "bobw:mark", None).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "(b) the topic gate comes before the cap: {b}");
    let (s, b) = rg_subscribe(&st, &bob, "alice/shared2", "bobw:mark", None).await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS, "(c) a readable topic reaches the cap: {b}");
}

/// R8 (green today): the host-topic branch is the authenticated-principal rule.
#[tokio::test]
async fn sub_registration_host_topic_rule_unchanged() {
    let Some(st) = rg_state(false) else { return };
    let (_, bob, _, _) = rg_tokens();
    rg_upload_mark(&st, "bobw:mark", "", &bob).await;
    let (s, b) = rg_subscribe(&st, &bob, "@host/checkpoint", "bobw:mark", None).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, _) = post(
        &st,
        "/v1/subscriptions",
        br#"{"topic":"@host/checkpoint","target":"bobw:mark"}"#,
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "anonymous under auth");
}

/// R9 (green today): a sub-token never reaches the gate (ADR-0092 D4).
#[tokio::test]
async fn sub_registration_by_sub_token_still_refused_before_the_gate() {
    let Some(st) = rg_state(false) else { return };
    let (alice, bob, _, _) = rg_tokens();
    rg_put(&st, "alice/shared", &alice, "s", Some(RG_OWNER_BOB)).await;
    rg_upload_mark(&st, "bobw:mark", "", &bob).await;
    let v = mint_sub_token_as(&st, &bob, &serde_json::json!({"prefix": "alice/shared"})).await;
    let sub = v["token"].as_str().unwrap().to_string();
    let (s, b) = rg_subscribe(&st, &sub, "alice/shared", "bobw:mark", None).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
    assert!(b.contains("path-scoped sub-token"), "the existing refusal: {b}");
}

// ---- delivery gate -------------------------------------------------------

/// D1: a record created through the defect (pre-gate) on a topic its registrant
/// cannot read is skipped -- not invoked, not deleted, and nothing leaks.
#[tokio::test]
async fn pre_gate_subscription_on_unreadable_topic_is_skipped_not_deleted() {
    let Some(st) = rg_state(false) else { return };
    let (alice, bob, _, _) = rg_tokens();
    rg_put(&st, "alice/secret", &alice, "s", Some(RG_OWNER_ONLY)).await;
    rg_upload_mark(&st, "bobw:mark", "", &bob).await;
    rg_insert_pre_gate(&st, "sub-pre-1", "bob", "bobw:mark", "alice/secret", None);

    let (s, before) = get_as(&st, "/v1/subscriptions/sub-pre-1", &bob).await;
    assert_eq!(s, StatusCode::OK, "{before}");
    let keys = |b: &str| -> Vec<String> {
        let v: serde_json::Value = serde_json::from_str(b).unwrap();
        v.as_object().unwrap().keys().cloned().collect()
    };
    let keys_before = keys(&before);

    let n = crate::registrations::deliver_event(&st, &rg_event("alice/secret", "onChange", 1)).await;
    assert_eq!(n, 0, "the read gate skips the delivery");
    assert_eq!(rg_n(&st, "bobw", &bob).await, 0, "the target was not invoked");
    assert!(st.regs.live.read().unwrap().contains_key("sub-pre-1"), "skipped, not deleted");
    let (s, after) = get_as(&st, "/v1/subscriptions/sub-pre-1", &bob).await;
    assert_eq!(s, StatusCode::OK, "{after}");
    assert_eq!(keys(&after), keys_before, "a skip leaves no registrant-visible field");
}

/// D1 (list surface, D3): bob's `GET /v1/subscriptions` has the same top-level
/// keys and per-item key set before and after a skip, so no skip field leaks
/// through the list either.
#[tokio::test]
async fn skip_leaves_the_subscription_list_shape_unchanged() {
    let Some(st) = rg_state(false) else { return };
    let (alice, bob, _, _) = rg_tokens();
    rg_put(&st, "alice/secret", &alice, "s", Some(RG_OWNER_ONLY)).await;
    rg_upload_mark(&st, "bobw:mark", "", &bob).await;
    rg_insert_pre_gate(&st, "sub-pre-9", "bob", "bobw:mark", "alice/secret", None);
    let shape = |b: &str| -> (Vec<String>, Vec<Vec<String>>) {
        let v: serde_json::Value = serde_json::from_str(b).unwrap();
        let top: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
        let items = v
            .as_object()
            .unwrap()
            .values()
            .filter_map(|x| x.as_array())
            .flatten()
            .map(|i| i.as_object().unwrap().keys().cloned().collect())
            .collect();
        (top, items)
    };
    let (s, before) = get_as(&st, "/v1/subscriptions", &bob).await;
    assert_eq!(s, StatusCode::OK, "{before}");
    let (top0, items0) = shape(&before);
    assert!(!items0.is_empty(), "control: the record is listed: {before}");
    let n = crate::registrations::deliver_event(&st, &rg_event("alice/secret", "onChange", 1)).await;
    assert_eq!(n, 0, "the read gate skips the delivery");
    let (s, after) = get_as(&st, "/v1/subscriptions", &bob).await;
    assert_eq!(s, StatusCode::OK, "{after}");
    assert_eq!(shape(&after), (top0, items0), "a skip leaves no field in the list");
}

/// Calls the quota ledger counts before D12's final delivery: the three
/// `PUT`s (create, revoke, re-grant); an upload is not counted (measured by
/// probing caps 1..7 against the current host). The cap is exactly this plus the one firing.
const RG_D12_SETUP_CALLS: u64 = 3;

/// D12: a skipped delivery charges no call quota. Every tenant has a cap of
/// "setup calls + 1"; three skips must leave that one call for the delivery
/// after the re-grant.
#[tokio::test]
async fn skipped_delivery_charges_no_quota() {
    let Some(st) = rg_state_full(false, 32, 0, Some(RG_D12_SETUP_CALLS + 1)) else { return };
    let (alice, bob, _, _) = rg_tokens();
    rg_put(&st, "alice/shared", &alice, "1", Some(RG_OWNER_BOB)).await;
    rg_upload_mark(&st, "bobw:mark", "", &bob).await;
    let (s, b) = rg_subscribe(&st, &bob, "alice/shared", "bobw:mark", None).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    rg_put(&st, "alice/shared", &alice, "2", Some(RG_OWNER_ONLY)).await;
    for seq in 1..=3 {
        crate::registrations::deliver_event(&st, &rg_event("alice/shared", "onChange", seq)).await;
    }
    assert_eq!(rg_n(&st, "bobw", &bob).await, 0, "three events while revoked: never invoked");
    rg_put(&st, "alice/shared", &alice, "3", Some(RG_OWNER_BOB)).await;
    let n = crate::registrations::deliver_event(&st, &rg_event("alice/shared", "onChange", 4)).await;
    assert_eq!(n, 1, "the one remaining call is spent on the real delivery");
    assert_eq!(rg_n(&st, "bobw", &bob).await, 1, "a skip charged the quota if this stays 0");
}

/// D2: revocation and re-grant take effect at the next event, both directions.
#[tokio::test]
async fn delivery_tracks_revocation_and_regrant() {
    let Some(st) = rg_state(false) else { return };
    let (alice, bob, _, _) = rg_tokens();
    rg_put(&st, "alice/shared", &alice, "1", Some(RG_OWNER_BOB)).await;
    rg_upload_mark(&st, "bobw:mark", "", &bob).await;
    let (s, b) = rg_subscribe(&st, &bob, "alice/shared", "bobw:mark", None).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");

    let ev = |seq| rg_event("alice/shared", "onChange", seq);
    assert_eq!(crate::registrations::deliver_event(&st, &ev(1)).await, 1);
    assert_eq!(rg_n(&st, "bobw", &bob).await, 1);
    rg_put(&st, "alice/shared", &alice, "2", Some(RG_OWNER_ONLY)).await;
    assert_eq!(crate::registrations::deliver_event(&st, &ev(2)).await, 0, "revoked");
    assert_eq!(rg_n(&st, "bobw", &bob).await, 1, "not invoked while revoked");
    rg_put(&st, "alice/shared", &alice, "3", Some(RG_OWNER_BOB)).await;
    assert_eq!(crate::registrations::deliver_event(&st, &ev(3)).await, 1, "re-granted");
    assert_eq!(rg_n(&st, "bobw", &bob).await, 2);
}

/// D3: anchor-policy changes and a descendant's own policy are re-resolved at
/// each delivery.
#[tokio::test]
async fn delivery_tracks_anchor_policy_changes() {
    let Some(st) = rg_state(true) else { return };
    let (alice, bob, _, _) = rg_tokens();
    let open = r#"{"inherit":true,"read":["owner","sub:bob"],"write":["owner"],"delete":["owner"]}"#;
    let shut = r#"{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}"#;
    rg_put(&st, "alicews", &alice, "a1", Some(open)).await;
    assert_eq!(
        put_json_as(&st, "/v1/alicews/doc", &alice, b"{}").await,
        StatusCode::NO_CONTENT
    );
    rg_upload_mark(&st, "bobw:mark", "", &bob).await;
    let (s, b) = rg_subscribe(&st, &bob, "alicews/doc", "bobw:mark", None).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");

    let ev = |seq| rg_event("alicews/doc", "onChange", seq);
    assert_eq!(crate::registrations::deliver_event(&st, &ev(1)).await, 1);
    rg_put(&st, "alicews", &alice, "a2", Some(shut)).await;
    assert_eq!(
        crate::registrations::deliver_event(&st, &ev(2)).await,
        0,
        "the anchor's read narrowed"
    );
    rg_put(&st, "alicews/doc", &alice, "d", Some(RG_OWNER_BOB)).await;
    assert_eq!(
        crate::registrations::deliver_event(&st, &ev(3)).await,
        1,
        "the descendant's own policy admits bob again"
    );
}

/// Subscribe bob to `alice/gone` (readable, or readable-then-revoked) for
/// `onDelete`, delete it as alice, and return the real `onDelete` event the bus
/// published (it carries `delete_pre_attrs`).
async fn rg_delete_and_tap(st: &Arc<AppState>, alice: &str, revoke_first: bool) -> crate::events::Event {
    let mut tap = st.event_bus.tap_subscribe();
    if revoke_first {
        rg_put(st, "alice/gone", alice, "2", Some(RG_OWNER_ONLY)).await;
    }
    assert_eq!(delete_as(st, "/v1/alice/gone", alice).await, StatusCode::NO_CONTENT);
    loop {
        let ev = tokio::time::timeout(std::time::Duration::from_secs(5), tap.recv())
            .await
            .expect("an onDelete event within 5s")
            .expect("tap open");
        if ev.name == "onDelete" && ev.topic == "alice/gone" {
            assert!(ev.delete_pre_attrs.is_some(), "the real event carries the snapshot");
            return ev;
        }
    }
}

/// D4 (green today): a reader at delete time receives the `onDelete`.
#[tokio::test]
async fn on_delete_delivered_to_a_reader_at_delete_time() {
    let Some(st) = rg_state(false) else { return };
    let (alice, bob, _, _) = rg_tokens();
    rg_put(&st, "alice/gone", &alice, "1", Some(RG_OWNER_BOB)).await;
    rg_upload_mark(&st, "bobw:mark", "", &bob).await;
    let (s, b) = rg_subscribe(&st, &bob, "alice/gone", "bobw:mark", Some("onDelete")).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let ev = rg_delete_and_tap(&st, &alice, false).await;
    assert_eq!(crate::registrations::deliver_event(&st, &ev).await, 1);
    assert_eq!(rg_n(&st, "bobw", &bob).await, 1);
}

/// D5: revoked BEFORE the delete -> the pre-delete authorization denies bob.
#[tokio::test]
async fn on_delete_withheld_from_a_principal_revoked_before_delete() {
    let Some(st) = rg_state(false) else { return };
    let (alice, bob, _, _) = rg_tokens();
    rg_put(&st, "alice/gone", &alice, "1", Some(RG_OWNER_BOB)).await;
    rg_upload_mark(&st, "bobw:mark", "", &bob).await;
    let (s, b) = rg_subscribe(&st, &bob, "alice/gone", "bobw:mark", Some("onDelete")).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let ev = rg_delete_and_tap(&st, &alice, true).await;
    assert_eq!(crate::registrations::deliver_event(&st, &ev).await, 0);
    assert_eq!(rg_n(&st, "bobw", &bob).await, 0, "not invoked");
}

/// D6: an `onDelete` with no pre-delete snapshot fails closed, even on a topic
/// the registrant can read (a forged event, or one that crossed PostgreSQL).
#[tokio::test]
async fn on_delete_without_snapshot_fails_closed_even_on_a_readable_topic() {
    let Some(st) = rg_state(false) else { return };
    let (alice, bob, _, _) = rg_tokens();
    rg_put(&st, "alice/shared", &alice, "1", Some(RG_OWNER_BOB)).await;
    rg_upload_mark(&st, "bobw:mark", "", &bob).await;
    let (s, b) = rg_subscribe(&st, &bob, "alice/shared", "bobw:mark", None).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    assert_eq!(
        crate::registrations::deliver_event(&st, &rg_event("alice/shared", "onChange", 1)).await,
        1,
        "control: a readable topic delivers"
    );
    let forged = crate::events::Event {
        delete_pre_attrs: None,
        ..rg_event("alice/shared", "onDelete", 2)
    };
    assert_eq!(crate::registrations::deliver_event(&st, &forged).await, 0);
    assert_eq!(rg_n(&st, "bobw", &bob).await, 1, "the forged onDelete invoked nothing");
}

/// D7: a subscription binds a PATH -- after deletion and on re-creation the
/// current object's policy decides.
#[tokio::test]
async fn events_after_delete_and_on_recreation_follow_the_new_object() {
    let Some(st) = rg_state(false) else { return };
    let (alice, bob, _, _) = rg_tokens();
    rg_put(&st, "alice/re", &alice, "1", Some(RG_OWNER_BOB)).await;
    rg_upload_mark(&st, "bobw:mark", "", &bob).await;
    let (s, b) = rg_subscribe(&st, &bob, "alice/re", "bobw:mark", None).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    assert_eq!(delete_as(&st, "/v1/alice/re", &alice).await, StatusCode::NO_CONTENT);

    let ev = |seq| rg_event("alice/re", "onChange", seq);
    assert_eq!(crate::registrations::deliver_event(&st, &ev(1)).await, 0, "absent path");
    rg_put(&st, "alice/re", &alice, "2", Some(RG_OWNER_ONLY)).await;
    assert_eq!(
        crate::registrations::deliver_event(&st, &ev(2)).await,
        0,
        "re-created under a policy that denies bob"
    );
    rg_put(&st, "alice/re", &alice, "3", Some(RG_OWNER_BOB)).await;
    assert_eq!(crate::registrations::deliver_event(&st, &ev(3)).await, 1, "admits bob again");
    assert_eq!(rg_n(&st, "bobw", &bob).await, 1);
}

async fn rg_upload_fwd(st: &Arc<AppState>, carol: &str) {
    // A relay carol publishes for others: under ADR-0108 a verb is born owner-only, so
    // the relay is opened with `exec=public` (the scenario is about the gate, not exec).
    rg_upload_mark(st, "carolr:fwd", "&runs_as=owner&exec=public", carol).await;
}

/// D8: the gate uses the REGISTRANT, never the target's run-as owner (no
/// confused deputy through a `runs_as=owner` relay that can read more).
#[tokio::test]
async fn gate_uses_registrant_not_runs_as_owner_target() {
    let Some(st) = rg_state(false) else { return };
    let (alice, bob, carol, _) = rg_tokens();
    rg_put(
        &st,
        "alice/c",
        &alice,
        "s",
        Some(r#"{"read":["owner","sub:carol"]}"#),
    )
    .await;
    rg_upload_fwd(&st, &carol).await;

    let (s, b) = rg_subscribe(&st, &bob, "alice/c", "carolr:fwd", None).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "(a) bob cannot read alice/c: {b}");
    rg_insert_pre_gate(&st, "sub-pre-8", "bob", "carolr:fwd", "alice/c", None);
    let n = crate::registrations::deliver_event(&st, &rg_event("alice/c", "onChange", 1)).await;
    assert_eq!(n, 0, "(b) a pre-gate record is skipped on the registrant's authority");
    assert_eq!(rg_n(&st, "carolr", &carol).await, 0, "carol's relay never ran");
}

/// D9 (green today): requiring the run-as owner to read too is REJECTED
/// (ADR-0110 alternative B) -- a conjunction gate would fail this.
#[tokio::test]
async fn gate_does_not_require_the_runs_as_owner_to_read() {
    let Some(st) = rg_state(false) else { return };
    let (alice, bob, carol, _) = rg_tokens();
    rg_put(&st, "alice/b", &alice, "s", Some(RG_OWNER_BOB)).await;
    rg_upload_fwd(&st, &carol).await;
    let (s, b) = rg_subscribe(&st, &bob, "alice/b", "carolr:fwd", None).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let n = crate::registrations::deliver_event(&st, &rg_event("alice/b", "onChange", 1)).await;
    assert_eq!(n, 1);
    assert_eq!(rg_n(&st, "carolr", &carol).await, 1);
}

/// D10: a skip never records the min gap, so the next PERMITTED delivery is not
/// suppressed by it; a delivery that does fire still starts the gap.
#[tokio::test]
async fn skip_does_not_consume_the_min_gap() {
    let Some(st) = rg_state_full(false, 32, 60_000, None) else { return };
    let (alice, bob, _, _) = rg_tokens();
    rg_put(&st, "alice/shared", &alice, "1", Some(RG_OWNER_BOB)).await;
    rg_upload_mark(&st, "bobw:mark", "", &bob).await;
    let (s, b) = rg_subscribe(&st, &bob, "alice/shared", "bobw:mark", None).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    rg_put(&st, "alice/shared", &alice, "2", Some(RG_OWNER_ONLY)).await;

    let ev = |seq| rg_event("alice/shared", "onChange", seq);
    assert_eq!(crate::registrations::deliver_event(&st, &ev(1)).await, 0, "revoked: skipped");
    rg_put(&st, "alice/shared", &alice, "3", Some(RG_OWNER_BOB)).await;
    assert_eq!(
        crate::registrations::deliver_event(&st, &ev(2)).await,
        1,
        "the skip left no gap behind"
    );
    assert_eq!(
        crate::registrations::deliver_event(&st, &ev(3)).await,
        0,
        "control: the gap is still enforced after a real firing"
    );
}

/// D11: under auth, an anonymous registrant on a host topic is skipped.
#[tokio::test]
async fn host_topic_delivery_skips_anonymous_registrant_under_auth() {
    let Some(st) = rg_state(false) else { return };
    let (_, bob, _, _) = rg_tokens();
    rg_upload_mark(&st, "bobw:mark", "", &bob).await;
    rg_insert_pre_gate(&st, "sub-pre-anon", "anonymous", "bobw:mark", "@host/checkpoint", None);
    rg_insert_pre_gate(&st, "sub-pre-bob", "bob", "bobw:mark", "@host/checkpoint", None);
    let ev = rg_event("@host/checkpoint", "checkpoint-finished", 1);
    assert_eq!(
        crate::registrations::deliver_event(&st, &ev).await,
        1,
        "only bob's record delivers"
    );
    assert_eq!(rg_n(&st, "bobw", &bob).await, 1);
}

// ---- discovery -----------------------------------------------------------

/// T1: the gate token is advertised wherever `verb-subscriptions` is.
#[tokio::test]
async fn verb_subscriptions_read_gate_token_advertised_with_verb_subscriptions() {
    let st = fresh_state();
    let (_s, _h, b) = send(
        &st,
        Request::builder()
            .method("GET")
            .uri("/.well-known/restact")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let doc: serde_json::Value = serde_json::from_str(&String::from_utf8_lossy(&b)).unwrap();
    let feats: Vec<&str> = doc["service"]["features"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(feats.contains(&"verb-subscriptions"), "sanity: {feats:?}");
    assert!(feats.contains(&"verb-subscriptions-read-gate"), "features: {feats:?}");
}

// =========================================================================
// ADR-0108 D7 — the `readers:<path>` verb-policy matcher: parse, validation,
// discovery token (Task 9). Evaluation at enforcement sites is Task 10.
// Red against the current host: `readers:` is an unknown matcher there.
// =========================================================================

/// Deploy `verb` (no imports) as `alice` and return the auth state.
async fn readers_fixture(verb: &str) -> (Arc<AppState>, String, String) {
    let st = auth_state();
    let (alice, bob) = alice_bob();
    deploy_demo_as(&st, &format!("verb={verb}"), &alice, &component_with_no_imports()).await;
    (st, alice, bob)
}

/// D7 — discovery advertises `readers-matchers`, on anonymous-open and auth-on hosts.
#[tokio::test]
async fn discovery_advertises_readers_matchers() {
    for st in [fresh_state(), auth_state()] {
        let (s, body) = get(&st, "/.well-known/restact").await;
        assert_eq!(s, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        let feats = v["service"]["features"].as_array().unwrap();
        assert!(feats.iter().any(|f| f == "readers-matchers"), "missing feature readers-matchers: {feats:?}");
    }
}

/// D7 — a bare string and a list are accepted in verb policy and round-trip as
/// written (one matcher reads back as a bare string, a list as a list).
#[tokio::test]
async fn readers_matcher_accepted_in_verb_policy_and_round_trips() {
    let (st, alice, _) = readers_fixture("rd:rt").await;
    let s = put_json_as(&st, "/v1/rd:rt/policy", &alice, br#"{"execute":"readers:ws/a"}"#).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "bare readers: matcher must be accepted");
    let pol = policy_json_as(&st, "rd:rt", &alice).await;
    assert_eq!(pol["execute"], "readers:ws/a", "{pol}");

    let s = put_json_as(&st, "/v1/rd:rt/policy", &alice, br#"{"execute":["readers:ws/a","readers:ws/b/c"]}"#).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let pol = policy_json_as(&st, "rd:rt", &alice).await;
    assert_eq!(list(&pol, "execute"), ["readers:ws/a", "readers:ws/b/c"], "{pol}");
}

/// D7 — valid in a verb's `read`, `execute` and `write` lists ("Verb policy only.
/// It is valid in a verb's `read`, `execute` and `write` lists").
#[tokio::test]
async fn readers_matcher_accepted_in_read_execute_and_write() {
    let (st, alice, _) = readers_fixture("rd:acts").await;
    for action in ["read", "execute", "write"] {
        let body = format!(r#"{{"{action}":["owner","readers:ws/a"]}}"#);
        let s = put_json_as(&st, "/v1/rd:acts/policy", &alice, body.as_bytes()).await;
        assert_eq!(s, StatusCode::NO_CONTENT, "readers: must be accepted in `{action}`");
        let pol = policy_json_as(&st, "rd:acts", &alice).await;
        assert_eq!(list(&pol, action), ["owner", "readers:ws/a"], "{action}: {pol}");
    }
}

/// D7 edge — mixed with other subjects in one list: all kept, order preserved,
/// and a malformed `readers:` among valid subjects refuses the whole write.
#[tokio::test]
async fn readers_matcher_mixed_with_other_subjects() {
    let (st, alice, _) = readers_fixture("rd:mix").await;
    let mixed = br#"{"execute":["owner","sub:bob","readers:ws/a","role:editor","group:g","scope:s","claim:k=v"]}"#;
    assert_eq!(put_json_as(&st, "/v1/rd:mix/policy", &alice, mixed).await, StatusCode::NO_CONTENT);
    let pol = policy_json_as(&st, "rd:mix", &alice).await;
    assert_eq!(
        list(&pol, "execute"),
        ["owner", "sub:bob", "readers:ws/a", "role:editor", "group:g", "scope:s", "claim:k=v"],
        "{pol}"
    );
    // One malformed readers: spoils the whole list and the stored policy is unchanged.
    let bad = br#"{"execute":["owner","readers:ws/a","readers:a/../b"]}"#;
    assert_eq!(put_json_as(&st, "/v1/rd:mix/policy", &alice, bad).await, StatusCode::BAD_REQUEST);
    let after = policy_json_as(&st, "rd:mix", &alice).await;
    assert_eq!(after, pol, "a refused write must change nothing");
}

/// D7 — malformed paths are 400 at policy write, never normalized.
#[tokio::test]
async fn readers_matcher_malformed_forms_are_400() {
    let (st, alice, _) = readers_fixture("rd:bad").await;
    // Establish a known policy that a refused write must not change.
    assert_eq!(
        put_json_as(&st, "/v1/rd:bad/policy", &alice, br#"{"execute":"readers:ws/ok"}"#).await,
        StatusCode::NO_CONTENT,
        "baseline: a well-formed readers: matcher is accepted"
    );
    let before = policy_json_as(&st, "rd:bad", &alice).await;
    for tok in [
        "readers:",            // empty path
        "readers:/abs",        // leading slash
        "readers:a/../b",      // `..` segment (never normalized to `b`)
        "readers:..",
        "readers:a/..",
        "readers:./a",         // `.` segment
        "readers:a/./b",
        "readers:a?x",         // query
        "readers:a#x",         // fragment
        "readers:a:v",         // verb
        "readers:a/b:v",
        "readers:a/*",         // wildcard segment
        "readers:*",
        "readers:a/{id}",      // template segment
    ] {
        let body = format!(r#"{{"execute":["{tok}"]}}"#);
        let s = put_json_as(&st, "/v1/rd:bad/policy", &alice, body.as_bytes()).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "`{tok}` must be 400 invalid-input");
    }
    assert_eq!(policy_json_as(&st, "rd:bad", &alice).await, before, "refused writes change nothing");
}

/// D7 — a 400 in verb policy is `invalid-input` (problem+json), not a bare status.
#[tokio::test]
async fn readers_matcher_malformed_is_invalid_input_problem() {
    let (st, alice, _) = readers_fixture("rd:prob").await;
    let (s, _, b) = vreq(&st, "PUT", "/v1/rd:prob/policy", &alice, &[], br#"{"execute":"readers:ws/a"}"#).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "baseline: well-formed readers: is accepted: {b}");
    let (s, _, b) = vreq(&st, "PUT", "/v1/rd:prob/policy", &alice, &[], br#"{"execute":["readers:/abs"]}"#).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    assert!(b.contains("invalid-input"), "problem type must be invalid-input: {b}");
}

/// D7 — refused in an object `$policy` (400); the write stores nothing. Green today
/// (`all_tokens_valid` already rejects the unknown token); it is the guard that
/// must stay green once a verb-policy parser learns `readers:`.
#[tokio::test]
async fn readers_matcher_refused_in_object_policy() {
    let st = auth_state();
    let (alice, _) = alice_bob();
    // Control: the same body with a supported matcher is accepted.
    assert_eq!(
        put_json_as(&st, "/v1/rdobj/0", &alice, br#"{"k":"v","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}"#).await,
        StatusCode::NO_CONTENT
    );
    for action in ["read", "write", "delete"] {
        // The other two actions stay valid, so only `readers:` can cause the 400.
        let mut pol = serde_json::json!({"read":["owner"],"write":["owner"],"delete":["owner"]});
        pol[action] = serde_json::json!(["owner", "readers:ws/a"]);
        let body = serde_json::json!({"k": "v", "$policy": pol}).to_string();
        let s = put_json_as(&st, "/v1/rdobj/1", &alice, body.as_bytes()).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "readers: in object $policy.{action} must be 400");
    }
    let (s, _) = get_as(&st, "/v1/rdobj/1", &alice).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "a refused write creates no object");
}

/// D7 — refused in a per-property ACL (400), for every ACL action; the
/// declaration stores nothing.
#[tokio::test]
async fn readers_matcher_refused_in_property_acl() {
    let (st, alice, _) = readers_fixture("rd:acl").await;
    // Control: the same declaration with a supported matcher is accepted.
    let ok = br#"[{"name":"body","acl":{"read":["owner"],"write":["owner"]}}]"#;
    assert_eq!(put_json_as(&st, "/v1/rd:acl/props", &alice, ok).await, StatusCode::NO_CONTENT);
    let (_, before) = get_as(&st, "/v1/rd:acl/props", &alice).await;
    for action in ["read", "write"] {
        let body = format!(r#"[{{"name":"body","acl":{{"{action}":["owner","readers:ws/a"]}}}}]"#);
        let s = put_json_as(&st, "/v1/rd:acl/props", &alice, body.as_bytes()).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "readers: in a property ACL `{action}` must be 400");
    }
    let (_, after) = get_as(&st, "/v1/rd:acl/props", &alice).await;
    assert_eq!(after, before, "refused declarations change nothing");
}

// =========================================================================
// ADR-0108 D7 — `readers:<path>` EVALUATION at every verb-policy enforcement
// site (Task 10). Task 9 made the subject parse; until Task 10 it is deny-all
// everywhere, so every positive assertion below is red against the current
// host and every negative one is a guard that must stay green after it.
//
// Sites covered (the verified inventory is pinned by
// `tests/adr0108_d7_readers_sites.rs`):
//   direct invoke + compose hop .. wasm_exec.rs  (`invoke_core` execute gate)
//   registration create .......... registrations.rs (`validate_target`)
//   registration firing .......... wasm_exec.rs execute gate, registrant authority
//   management read .............. management.rs `deny(.., Action::Read, ..)`
//   verb replace (write) ......... management.rs POST /v1/modules replacement gate
//   object-delete cascade ........ wasm_exec/data.rs write precheck
// The process backend runs the same gate inside the worker; its black-box
// coverage is the conformance suite (both backends) and a worker round trip in
// `process_exec.rs`.
// =========================================================================

/// `PUT /v1/<path>` an object with the given `$policy.read` list (owner-only
/// write and delete), as `token`.
async fn rd_put_object(st: &Arc<AppState>, path: &str, token: &str, read: &[&str]) {
    let body = serde_json::json!({
        "n": "1",
        "$policy": {"read": read, "write": ["owner"], "delete": ["owner"]}
    })
    .to_string();
    let s = put_json_as(st, &format!("/v1/{path}"), token, body.as_bytes()).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "PUT {path}");
}

/// Deploy `verb` (demo component) as `token` and set a FULL explicit verb policy,
/// so the test does not depend on the born-private default of Task 7.
async fn rd_deploy_with_policy(
    st: &Arc<AppState>,
    demo: &[u8],
    query: &str,
    verb: &str,
    token: &str,
    policy: serde_json::Value,
) {
    deploy_demo_as(st, query, token, demo).await;
    let s = put_json_as(st, &format!("/v1/{verb}/policy"), token, policy.to_string().as_bytes()).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "PUT policy of {verb}");
}

async fn rd_invoke(st: &Arc<AppState>, verb: &str, token: &str) -> StatusCode {
    post_as(st, &format!("/v1/{verb}"), token, b"echo hi").await.0
}

/// D7 direct invoke: member admitted; non-member 403; anonymous 401; a revoked
/// read grant is honoured on the very next call (live, no cache); restoring it
/// re-admits; deleting the object fails closed for everyone but the verb owner.
#[tokio::test]
async fn readers_execute_is_live_at_direct_invoke_and_fails_closed_when_object_absent() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state();
    let (alice, bob) = alice_bob();
    let carol = mint(r#"{"sub":"carol","exp":9999999999}"#);
    rd_put_object(&st, "rdd/ws", &alice, &["owner", "sub:bob"]).await;
    rd_deploy_with_policy(
        &st,
        &demo,
        "verb=rdd:run",
        "rdd:run",
        &alice,
        serde_json::json!({"read":["owner"],"execute":["owner","readers:rdd/ws"],"write":["owner"]}),
    )
    .await;

    assert_eq!(rd_invoke(&st, "rdd:run", &bob).await, StatusCode::OK, "member");
    assert_eq!(rd_invoke(&st, "rdd:run", &carol).await, StatusCode::FORBIDDEN, "non-member");
    assert_eq!(rd_invoke(&st, "rdd:run", &alice).await, StatusCode::OK, "verb owner via `owner`");
    let (s, _) = post(&st, "/v1/rdd:run", b"echo hi").await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "anonymous cannot read a private object");

    // Revoke bob's read grant: the NEXT invoke is 403.
    rd_put_object(&st, "rdd/ws", &alice, &["owner"]).await;
    assert_eq!(rd_invoke(&st, "rdd:run", &bob).await, StatusCode::FORBIDDEN, "revoked, no cache");
    // Restore it: admitted again, on the next call.
    rd_put_object(&st, "rdd/ws", &alice, &["owner", "sub:bob"]).await;
    assert_eq!(rd_invoke(&st, "rdd:run", &bob).await, StatusCode::OK, "re-granted");

    // Delete the object: absent => non-match for everyone except via `owner`.
    assert_eq!(delete_as(&st, "/v1/rdd/ws", &alice).await, StatusCode::NO_CONTENT);
    assert_eq!(rd_invoke(&st, "rdd:run", &bob).await, StatusCode::FORBIDDEN, "object deleted");
    assert_eq!(rd_invoke(&st, "rdd:run", &carol).await, StatusCode::FORBIDDEN, "object deleted");
    assert_eq!(rd_invoke(&st, "rdd:run", &alice).await, StatusCode::OK, "owner matcher still admits");
}

/// D7 fail closed with `readers:` as the ONLY matcher: the object's owner is
/// admitted while the object exists and is refused once it is gone.
#[tokio::test]
async fn readers_only_matcher_admits_object_reader_and_refuses_when_absent() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state();
    let (alice, bob) = alice_bob();
    rd_put_object(&st, "rdo/ws", &alice, &["owner"]).await;
    // The verb is bob's; the object is alice's.
    rd_deploy_with_policy(
        &st,
        &demo,
        "verb=rdo:run",
        "rdo:run",
        &bob,
        serde_json::json!({"read":["owner"],"execute":["readers:rdo/ws"],"write":["owner"]}),
    )
    .await;
    assert_eq!(rd_invoke(&st, "rdo:run", &alice).await, StatusCode::OK, "object owner reads it");
    assert_eq!(
        rd_invoke(&st, "rdo:run", &bob).await,
        StatusCode::FORBIDDEN,
        "the VERB owner is not an object reader: readers: is the only matcher"
    );
    assert_eq!(delete_as(&st, "/v1/rdo/ws", &alice).await, StatusCode::NO_CONTENT);
    assert_eq!(rd_invoke(&st, "rdo:run", &alice).await, StatusCode::FORBIDDEN, "absent => fail closed");
}

/// D7: "A publicly readable object therefore admits the anonymous principal too."
#[tokio::test]
async fn readers_on_a_public_object_admits_the_anonymous_principal() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state();
    let (alice, _) = alice_bob();
    rd_put_object(&st, "rdp/ws", &alice, &["public"]).await;
    rd_deploy_with_policy(
        &st,
        &demo,
        "verb=rdp:run",
        "rdp:run",
        &alice,
        serde_json::json!({"read":["owner"],"execute":["readers:rdp/ws"],"write":["owner"]}),
    )
    .await;
    let (s, b) = post(&st, "/v1/rdp:run", b"echo hi").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    rd_put_object(&st, "rdp/ws", &alice, &["owner"]).await;
    let (s, _) = post(&st, "/v1/rdp:run", b"echo hi").await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "no longer public: anonymous is refused");
}

/// I-1: a public object's `readers:` verb is decided by the resolver (read=public
/// admits every authenticated caller, bob included), and tightening the object's
/// read policy is honoured on the next call — never a widened fallback.
#[tokio::test]
async fn readers_on_a_public_object_is_decided_by_the_resolver_for_a_plain_member() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state();
    let (alice, bob) = alice_bob();
    rd_put_object(&st, "rdq/ws", &alice, &["public"]).await;
    rd_deploy_with_policy(
        &st,
        &demo,
        "verb=rdq:run",
        "rdq:run",
        &alice,
        serde_json::json!({"read":["owner"],"execute":["readers:rdq/ws"],"write":["owner"]}),
    )
    .await;
    assert_eq!(rd_invoke(&st, "rdq:run", &bob).await, StatusCode::OK);
    rd_put_object(&st, "rdq/ws", &alice, &["owner"]).await;
    assert_eq!(rd_invoke(&st, "rdq:run", &bob).await, StatusCode::FORBIDDEN);
}

/// I-2: a persisted `readers:` verb policy survives a host restart (it is loaded
/// through `parse_verb_subjects`) and is still live afterwards.
#[tokio::test]
async fn readers_verb_policy_survives_a_restart_and_stays_live() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let data = tempfile::tempdir().unwrap();
    let (alice, bob) = alice_bob();
    let carol = mint(r#"{"sub":"carol","exp":9999999999}"#);
    {
        let store = Arc::new(crate::store::FsStore::open(data.path()).unwrap());
        let exec = WasmtimeExecutor::new(store).expect("exec");
        let st = mk_state(Arc::new(exec), Some(TEST_SECRET.to_vec()), Default::default());
        rd_put_object(&st, "rds/ws", &alice, &["owner", "sub:bob"]).await;
        rd_deploy_with_policy(
            &st,
            &demo,
            "verb=rds:run",
            "rds:run",
            &alice,
            serde_json::json!({"read":["owner"],"execute":["readers:rds/ws"],"write":["owner"]}),
        )
        .await;
        assert_eq!(rd_invoke(&st, "rds:run", &bob).await, StatusCode::OK);
    }
    let store = Arc::new(crate::store::FsStore::open(data.path()).unwrap());
    let exec = WasmtimeExecutor::new(store).expect("exec after restart");
    let st = mk_state(Arc::new(exec), Some(TEST_SECRET.to_vec()), Default::default());
    assert_eq!(rd_invoke(&st, "rds:run", &bob).await, StatusCode::OK, "member admitted after restart");
    assert_eq!(rd_invoke(&st, "rds:run", &carol).await, StatusCode::FORBIDDEN, "non-member refused after restart");
    let pol = policy_json_as(&st, "rds:run", &alice).await;
    assert_eq!(list(&pol, "execute"), ["readers:rds/ws"], "{pol}");
}

/// B-1: a store error while resolving the governing ANCHOR is a non-match, never a
/// fall-through to the default `read=[public]`. FsStore, inheritance on, only the
/// anchor's state file corrupted.
#[tokio::test]
async fn readers_fails_closed_when_the_governing_anchor_record_is_unreadable() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let data = tempfile::tempdir().unwrap();
    let store = Arc::new(crate::store::FsStore::open(data.path()).unwrap());
    let mut exec = WasmtimeExecutor::new(store).expect("exec");
    exec.set_policy_inheritance(true);
    let mut st = mk_state(Arc::new(exec), Some(TEST_SECRET.to_vec()), Default::default());
    Arc::get_mut(&mut st).expect("sole owner").policy_inheritance = true;
    let (alice, bob) = alice_bob();
    assert_eq!(
        put_json_as(
            &st,
            "/v1/rdf",
            &alice,
            br#"{"$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(put_json_as(&st, "/v1/rdf/p1", &alice, br#"{"body":"hi"}"#).await, StatusCode::NO_CONTENT);
    rd_deploy_with_policy(
        &st,
        &demo,
        "verb=rdf:run",
        "rdf:run",
        &alice,
        serde_json::json!({"read":["owner"],"execute":["readers:rdf/p1"],"write":["owner","readers:rdf/p1"]}),
    )
    .await;
    // Healthy: the anchor (owner-only read) refuses bob and the anonymous caller.
    assert_eq!(rd_invoke(&st, "rdf:run", &bob).await, StatusCode::FORBIDDEN);
    assert_eq!(post(&st, "/v1/rdf:run", b"echo hi").await.0, StatusCode::UNAUTHORIZED);
    // Corrupt ONLY the anchor's state file.
    let anchor_file = data
        .path()
        .join("state")
        .join(format!("{}.json", crate::store::sha256_hex(b"rdf")));
    assert!(anchor_file.exists());
    std::fs::write(&anchor_file, b"{ not json").unwrap();
    assert_eq!(rd_invoke(&st, "rdf:run", &bob).await, StatusCode::FORBIDDEN, "bob must stay refused");
    assert_eq!(
        post(&st, "/v1/rdf:run", b"echo hi").await.0,
        StatusCode::UNAUTHORIZED,
        "anonymous must stay refused"
    );
    let (s, b) = upload_as(&st, "verb=rdf:run", &bob, &demo).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "bob must not replace the verb's code: {b}");
}

/// N-1/N-6: every failure inside the `readers:` resolver is a non-match with ONE
/// path-only `warn` (no principal, no record content): an error on the named
/// object, on an intermediate ancestor, a mode-000 record, and a readable record
/// whose `$policy` value is corrupt (own, or on an ancestor the walk visits).
#[test]
fn readers_resolver_fails_closed_with_a_path_only_warn_on_every_store_or_record_fault() {
    use crate::policy::ReadersResolver;
    use crate::telemetry::test_capture::CaptureLayer;
    use tracing_subscriber::layer::SubscriberExt;
    use crate::auth::Principal;
    use std::collections::BTreeMap;
    const SENTINEL: &str = "SENTINEL-T10-RECORD";
    let data = tempfile::tempdir().unwrap();
    let store = Arc::new(crate::store::FsStore::open(data.path()).unwrap());
    let mut exec = WasmtimeExecutor::new(store.clone()).expect("exec");
    exec.set_policy_inheritance(true);
    let bob = Principal { subject: Some("bob".to_string()), ..Principal::default() };
    let put = |path: &str, policy: &str| {
        let mut a = BTreeMap::new();
        a.insert("n".to_string(), "1".to_string());
        a.insert("$owner".to_string(), "alice".to_string());
        a.insert("$policy".to_string(), policy.to_string());
        store.put_attrs(path, &a).unwrap();
    };
    let state_file = |path: &str| {
        data.path().join("state").join(format!("{}.json", crate::store::sha256_hex(path.as_bytes())))
    };
    let anchor = r#"{"inherit":true,"read":["owner","sub:bob"],"write":["owner"],"delete":["owner"]}"#;
    let reset = || {
        put("rdn", anchor);
        put("rdn/mid", r#"{"read":["owner","sub:bob"],"write":["owner"],"delete":["owner"]}"#);
        // The object carries no `$policy` of its own (anchor-governed).
        let mut a = BTreeMap::new();
        a.insert("n".to_string(), "1".to_string());
        store.put_attrs("rdn/mid/obj", &a).unwrap();
        // A second, own-policy object.
        put("rdn/own", r#"{"read":["owner","sub:bob"],"write":["owner"],"delete":["owner"]}"#);
    };
    let r = crate::executors::ExecutorReaders(&exec);
    let layer = CaptureLayer::new();
    let _g = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
    let warns = |layer: &CaptureLayer| -> Vec<String> {
        layer
            .events()
            .into_iter()
            .filter(|e| e.level == "WARN")
            .filter_map(|e| e.fields.get("message").cloned())
            .collect()
    };

    reset();
    // Healthy controls: the anchor admits bob (through the policy-less object)
    // and an own-policy object admits bob; no warn is written.
    assert!(r.principal_can_read("rdn/mid/obj", &bob));
    assert!(r.principal_can_read("rdn/own", &bob));
    assert!(warns(&layer).is_empty(), "healthy resolution is silent: {:?}", warns(&layer));

    // (path, what to break, how)
    type Break<'a> = Box<dyn Fn() + 'a>;
    let cases: Vec<(&str, &str, Break)> = vec![
        ("rdn/mid/obj", "named object record unparseable", Box::new(|| {
            std::fs::write(state_file("rdn/mid/obj"), format!("{{ {SENTINEL}")).unwrap()
        })),
        ("rdn/mid/obj", "intermediate ancestor record unparseable", Box::new(|| {
            std::fs::write(state_file("rdn/mid"), format!("{{ {SENTINEL}")).unwrap()
        })),
        ("rdn/mid/obj", "anchor record unparseable", Box::new(|| {
            std::fs::write(state_file("rdn"), format!("{{ {SENTINEL}")).unwrap()
        })),
        ("rdn/mid/obj", "intermediate record mode 000", Box::new(|| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(state_file("rdn/mid"), std::fs::Permissions::from_mode(0o000)).unwrap()
        })),
        ("rdn/own", "own $policy value unparseable", Box::new(|| {
            put("rdn/own", &format!("{{ {SENTINEL}"))
        })),
        ("rdn/mid/obj", "ancestor $policy value unparseable", Box::new(|| {
            put("rdn/mid", &format!("{{ {SENTINEL}"))
        })),
        ("rdn/mid/obj", "anchor $policy value unparseable", Box::new(|| {
            put("rdn", &format!("{{ {SENTINEL}"))
        })),
    ];
    for (path, what, brk) in cases {
        reset();
        // Restore perms from a previous mode-000 case.
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(state_file("rdn/mid"), std::fs::Permissions::from_mode(0o644));
        }
        let before = warns(&layer).len();
        brk();
        // A mode-000 file is still readable by root; skip that case if so.
        if what.contains("mode 000") && std::fs::read(state_file("rdn/mid")).is_ok() {
            eprintln!("  (skip) running as a user that ignores file modes");
            continue;
        }
        assert!(!r.principal_can_read(path, &bob), "{what}: must fail closed for bob");
        let owner = Principal { subject: Some("alice".to_string()), ..Principal::default() };
        assert!(!r.principal_can_read(path, &owner), "{what}: fails closed for everyone");
        let w = warns(&layer);
        let new: Vec<&String> = w.iter().skip(before).collect();
        assert_eq!(new.len(), 2, "{what}: one warn per evaluation: {new:?}");
        for line in new {
            assert!(line.contains(path), "{what}: names the path: {line}");
            assert!(!line.contains("bob") && !line.contains("alice"), "{what}: no principal: {line}");
            assert!(!line.contains(SENTINEL), "{what}: no record content: {line}");
        }
    }
}

/// I-1: the resolver applies a path-scoped sub-token's confinement: an
/// out-of-scope principal is refused even where its subject could read.
#[tokio::test]
async fn readers_resolver_applies_sub_token_confinement() {
    use crate::auth::{Principal, SubScope};
    let st = auth_state();
    let (alice, _) = alice_bob();
    rd_put_object(&st, "rdz/ws", &alice, &["public"]).await;
    let scoped = |prefix: &str| Principal {
        subject: Some("bob".to_string()),
        sub_scope: Some(SubScope { prefix: prefix.to_string(), read_only: true }),
        ..Principal::default()
    };
    let r = crate::executors::ExecutorReaders(st.exec.as_ref());
    use crate::policy::ReadersResolver;
    assert!(r.principal_can_read("rdz/ws", &Principal { subject: Some("bob".into()), ..Principal::default() }));
    assert!(r.principal_can_read("rdz/ws", &scoped("rdz")), "in scope");
    assert!(!r.principal_can_read("rdz/ws", &scoped("elsewhere")), "out of scope");
    assert!(!r.principal_can_read("rdz/ws", &scoped("rd")), "byte prefix is not a segment prefix");
}

/// D7 compose: runs-as-caller means the callee's `readers:` gate is evaluated
/// at the inner hop for the ORIGINAL caller, live.
#[tokio::test]
async fn readers_gate_is_evaluated_at_a_compose_hop_for_the_original_caller() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state();
    let (alice, bob) = alice_bob();
    let carol = mint(r#"{"sub":"carol","exp":9999999999}"#);
    rd_put_object(&st, "rdc/ws", &alice, &["owner", "sub:bob"]).await;
    rd_deploy_with_policy(
        &st,
        &demo,
        "verb=rdc:inner",
        "rdc:inner",
        &alice,
        serde_json::json!({"read":["owner"],"execute":["readers:rdc/ws"],"write":["owner"]}),
    )
    .await;
    rd_deploy_with_policy(
        &st,
        &demo,
        "verb=rdc:outer&calls=rdc:inner",
        "rdc:outer",
        &alice,
        serde_json::json!({"read":["owner"],"execute":["public"],"write":["owner"]}),
    )
    .await;
    let via = |who: &String| {
        let st = st.clone();
        let who = who.clone();
        async move { post_as(&st, "/v1/rdc:outer", &who, b"call rdc:inner echo hi").await }
    };
    let (s, b) = via(&bob).await;
    assert_eq!(s, StatusCode::OK, "member composes through: {b}");
    assert!(b.contains("via rdc:inner: hi"), "{b}");
    assert_eq!(via(&carol).await.0, StatusCode::FORBIDDEN, "non-member refused at the inner hop");
    rd_put_object(&st, "rdc/ws", &alice, &["owner"]).await;
    assert_eq!(via(&bob).await.0, StatusCode::FORBIDDEN, "revoked: refused at the inner hop, live");
    assert_eq!(delete_as(&st, "/v1/rdc/ws", &alice).await, StatusCode::NO_CONTENT);
    assert_eq!(via(&bob).await.0, StatusCode::FORBIDDEN, "absent object: fail closed at the inner hop");
}

/// D7 management read: a verb whose `read` list names `readers:` gates its
/// `meta` and `code` reads live, and fails closed when the object is absent.
#[tokio::test]
async fn readers_in_read_policy_gates_management_reads_live() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state();
    let (alice, bob) = alice_bob();
    let carol = mint(r#"{"sub":"carol","exp":9999999999}"#);
    rd_put_object(&st, "rdm/ws", &alice, &["owner", "sub:bob"]).await;
    rd_deploy_with_policy(
        &st,
        &demo,
        "verb=rdm:v",
        "rdm:v",
        &alice,
        serde_json::json!({"read":["owner","readers:rdm/ws"],"execute":["owner"],"write":["owner"]}),
    )
    .await;
    for facet in ["meta", "code"] {
        let uri = format!("/v1/rdm:v/{facet}");
        assert_eq!(get_as(&st, &uri, &bob).await.0, StatusCode::OK, "member reads {facet}");
        assert_eq!(get_as(&st, &uri, &carol).await.0, StatusCode::FORBIDDEN, "non-member {facet}");
    }
    rd_put_object(&st, "rdm/ws", &alice, &["owner"]).await;
    assert_eq!(get_as(&st, "/v1/rdm:v/meta", &bob).await.0, StatusCode::FORBIDDEN, "revoked");
    rd_put_object(&st, "rdm/ws", &alice, &["owner", "sub:bob"]).await;
    assert_eq!(get_as(&st, "/v1/rdm:v/meta", &bob).await.0, StatusCode::OK, "re-granted");
    assert_eq!(delete_as(&st, "/v1/rdm/ws", &alice).await, StatusCode::NO_CONTENT);
    assert_eq!(get_as(&st, "/v1/rdm:v/meta", &bob).await.0, StatusCode::FORBIDDEN, "absent object");
    assert_eq!(get_as(&st, "/v1/rdm:v/meta", &alice).await.0, StatusCode::OK, "owner matcher admits");
}

/// D7 write site (replacement through `POST /v1/modules`, ADR-0060 D1): a
/// non-owner replacement must satisfy the registration's own `write` list.
#[tokio::test]
async fn readers_in_write_policy_gates_verb_replacement_live() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state();
    let (alice, bob) = alice_bob();
    let carol = mint(r#"{"sub":"carol","exp":9999999999}"#);
    rd_put_object(&st, "rdw/ws", &alice, &["owner", "sub:bob"]).await;
    rd_deploy_with_policy(
        &st,
        &demo,
        "verb=rdw:v",
        "rdw:v",
        &alice,
        serde_json::json!({"read":["owner"],"execute":["owner"],"write":["owner","readers:rdw/ws"]}),
    )
    .await;
    let replace = |who: &String| {
        let st = st.clone();
        let demo = demo.clone();
        let who = who.clone();
        async move { upload_as(&st, "verb=rdw:v", &who, &demo).await.0 }
    };
    assert_eq!(replace(&carol).await, StatusCode::FORBIDDEN, "non-member");
    assert_eq!(replace(&bob).await, StatusCode::CREATED, "member passes the write gate");
    rd_put_object(&st, "rdw/ws", &alice, &["owner"]).await;
    assert_eq!(replace(&bob).await, StatusCode::FORBIDDEN, "revoked, live");
}

/// D7 write site (object DELETE cascade precheck, wasm_exec/data.rs): the
/// caller must be able to write every verb bound to the object.
#[tokio::test]
async fn readers_in_write_policy_gates_the_object_delete_cascade_live() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let store = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("exec");
    let st = mk_state_bound(
        Arc::new(exec),
        Some(TEST_SECRET.to_vec()),
        Default::default(),
        crate::policy::ObjectBinding::AutoCreate,
    );
    let (alice, bob) = alice_bob();
    // The gate object is bob's and private to him.
    rd_put_object(&st, "rdx/gate", &bob, &["owner"]).await;
    // Alice's verb on alice's auto-created object `rdx`; its write list is ONLY readers:.
    rd_deploy_with_policy(
        &st,
        &demo,
        "verb=rdx:v",
        "rdx:v",
        &alice,
        serde_json::json!({"read":["owner"],"execute":["owner"],"write":["readers:rdx/gate"]}),
    )
    .await;
    assert_eq!(
        delete_as(&st, "/v1/rdx", &alice).await,
        StatusCode::FORBIDDEN,
        "alice cannot read rdx/gate, so she may not cascade-remove the verb"
    );
    assert_eq!(get_as(&st, "/v1/rdx:v/meta", &alice).await.0, StatusCode::OK, "verb survived");
    rd_put_object(&st, "rdx/gate", &bob, &["owner", "sub:alice"]).await;
    assert_eq!(
        delete_as(&st, "/v1/rdx", &alice).await,
        StatusCode::NO_CONTENT,
        "granted read on the gate: the cascade is allowed"
    );
}

/// D7 registrations: creation checks the registrant's attenuated (subject-only)
/// authority against `readers:`, and every FIRING re-evaluates it live under the
/// same authority (schedule and subscription alike).
#[tokio::test]
async fn readers_gate_registration_creation_and_every_firing_live() {
    let st = match js_auth_state() {
        Some(s) => s,
        None => {
            require_js_or_skip("js-runner unavailable (ADR-0108 D7 registrations)");
            return;
        }
    };
    let (alice, bob) = alice_bob();
    let carol = mint(r#"{"sub":"carol","exp":9999999999}"#);
    rd_put_object(&st, "rdr/ws", &alice, &["owner", "sub:bob"]).await;
    // The bound object the target counts into: publicly writable so a registrant can bump it.
    let s = put_json_as(
        &st,
        "/v1/rdnpc",
        &alice,
        br#"{"count":"0","$policy":{"read":["public"],"write":["public"],"delete":["owner"]}}"#,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let tick = r#"function invoke(i){ var n = Number(obj.get("count")||"0")+1; obj.set("count", String(n)); return String(n); }"#;
    let (s, b) = upload_src_as(&st, "verb=rdnpc:tick&kind=action&lang=text/javascript", &alice, "text/javascript", tick).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let s = put_json_as(
        &st,
        "/v1/rdnpc:tick/policy",
        &alice,
        br#"{"read":["owner"],"execute":["owner","readers:rdr/ws"],"write":["owner"]}"#,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let count = |st: Arc<AppState>, who: String| async move {
        let (_, repr) = get_as(&st, "/v1/rdnpc", &who).await;
        let v: serde_json::Value = serde_json::from_str(&repr).unwrap_or_default();
        v["count"].as_str().unwrap_or("?").to_string()
    };

    // Creation: the member registers; the non-member is refused up front.
    let sched = br#"{"target":"rdnpc:tick","intervalSeconds":10}"#;
    let (s, b) = post_as(&st, "/v1/schedules", &carol, sched).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "non-member cannot register: {b}");
    let (s, b) = post_as(&st, "/v1/schedules", &bob, sched).await;
    assert_eq!(s, StatusCode::CREATED, "member registers a schedule: {b}");
    for topic in ["rdr/t1", "rdr/t2"] {
        // ADR-0110: a subscription's topic must exist and be readable by the
        // subscriber, so it is a real, publicly readable object (the `readers:`
        // gate under test is on the TARGET verb, keyed to `rdr/ws`, not on the topic).
        rd_put_object(&st, topic, &alice, &["public"]).await;
        let body = format!(r#"{{"topic":"{topic}","target":"rdnpc:tick","event":"say"}}"#);
        let (s, b) = post_as(&st, "/v1/subscriptions", &bob, body.as_bytes()).await;
        assert_eq!(s, StatusCode::CREATED, "member registers a subscription on {topic}: {b}");
    }

    // Firing while a member: the target runs under bob's registrant authority.
    let t0 = crate::store::now_unix();
    assert_eq!(crate::registrations::fire_due_schedules(&st, t0 + 10).await, 1);
    assert_eq!(count(st.clone(), alice.clone()).await, "1", "member's schedule firing landed");
    let ev = |topic: &str, seq: u64| crate::events::Event {
        seq,
        topic: topic.into(),
        name: "say".into(),
        data: "hi".into(),
        ..Default::default()
    };
    crate::registrations::deliver_event(&st, &ev("rdr/t1", 1)).await;
    assert_eq!(count(st.clone(), alice.clone()).await, "2", "member's subscription firing landed");

    // Revoke bob's read: the next firings are denied at the execute gate.
    rd_put_object(&st, "rdr/ws", &alice, &["owner"]).await;
    crate::registrations::fire_due_schedules(&st, t0 + 20).await;
    crate::registrations::deliver_event(&st, &ev("rdr/t2", 2)).await;
    assert_eq!(count(st.clone(), alice.clone()).await, "2", "revoked: neither registration fires");
    let (s, b) = post_as(&st, "/v1/schedules", &bob, sched).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "revoked: a new registration is refused: {b}");
}

/// D7 "Never evaluated outside verb policy": a `readers:` token that is stored
/// in an OBJECT's `$policy` out of band is a non-match and is never resolved
/// (no recursion, no widening). The positive control (`sub:carol` in the same
/// list) proves the resolver is live for the gated verb.
#[tokio::test]
async fn readers_token_inside_object_policy_is_a_non_match_and_never_recursed() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state();
    let (alice, bob) = alice_bob();
    let carol = mint(r#"{"sub":"carol","exp":9999999999}"#);
    // ws/b is world-readable: if `readers:rdn/b` WERE evaluated for ws/a, bob would read ws/a.
    rd_put_object(&st, "rdn/b", &alice, &["public"]).await;
    rd_put_object(&st, "rdn/a", &alice, &["owner", "sub:carol"]).await;
    // Overwrite ws/a's policy out of band (the HTTP path refuses `readers:`).
    let mut attrs = std::collections::BTreeMap::new();
    attrs.insert("n".to_string(), "1".to_string());
    attrs.insert(
        "$policy".to_string(),
        r#"{"read":["owner","sub:carol","readers:rdn/b"],"write":["owner"],"delete":["owner"]}"#.to_string(),
    );
    let alice_p = crate::auth::Principal { subject: Some("alice".into()), ..Default::default() };
    st.exec
        .object_put("rdn/a", &alice_p, attrs, None)
        .expect("out-of-band store of a readers: token in object $policy");
    rd_deploy_with_policy(
        &st,
        &demo,
        "verb=rdn:run",
        "rdn:run",
        &alice,
        serde_json::json!({"read":["owner"],"execute":["readers:rdn/a"],"write":["owner"]}),
    )
    .await;
    assert_eq!(rd_invoke(&st, "rdn:run", &carol).await, StatusCode::OK, "control: carol reads rdn/a");
    assert_eq!(
        rd_invoke(&st, "rdn:run", &bob).await,
        StatusCode::FORBIDDEN,
        "a readers: token in object $policy is never evaluated, however it was stored"
    );
}

/// D7 "chain": `readers:<path>` follows the object's governing anchor (ADR-0062)
/// when it has no `$policy` of its own, and tracks changes to the ANCHOR live. A
/// verb's `readers:` never consults another VERB's policy (resolution is the
/// object-read decision only).
#[tokio::test]
async fn readers_resolves_through_an_inherited_anchor_policy_live() {
    let demo = require!(read_artifact(DEMO), "demo.wasm");
    let st = auth_state_inherit();
    let (alice, bob) = alice_bob();
    let carol = mint(r#"{"sub":"carol","exp":9999999999}"#);
    let anchor = |read: &str| {
        format!(r#"{{"$policy":{{"inherit":true,"read":{read},"write":["owner"],"delete":["owner"]}}}}"#)
    };
    assert_eq!(
        put_json_as(&st, "/v1/rdi", &alice, anchor(r#"["owner","sub:bob"]"#).as_bytes()).await,
        StatusCode::NO_CONTENT
    );
    // A policy-less child: its read decision is the anchor's.
    assert_eq!(
        put_json_as(&st, "/v1/rdi/pages/p1", &alice, br#"{"body":"hi"}"#).await,
        StatusCode::NO_CONTENT
    );
    rd_deploy_with_policy(
        &st,
        &demo,
        "verb=rdi:run",
        "rdi:run",
        &alice,
        serde_json::json!({"read":["owner"],"execute":["readers:rdi/pages/p1"],"write":["owner"]}),
    )
    .await;
    assert_eq!(rd_invoke(&st, "rdi:run", &bob).await, StatusCode::OK, "admitted via the anchor");
    assert_eq!(rd_invoke(&st, "rdi:run", &carol).await, StatusCode::FORBIDDEN, "anchor does not admit carol");
    assert_eq!(
        put_json_as(&st, "/v1/rdi", &alice, anchor(r#"["owner"]"#).as_bytes()).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(rd_invoke(&st, "rdi:run", &bob).await, StatusCode::FORBIDDEN, "anchor revoked: live");

    // The verb whose execute is `readers:<another verb's route>` resolves the
    // OBJECT at that path only; the target verb's own execute policy (public here)
    // is never consulted, and there is no object there to read.
    rd_deploy_with_policy(
        &st,
        &demo,
        "verb=rdi:pub",
        "rdi:pub",
        &alice,
        serde_json::json!({"read":["owner"],"execute":["public"],"write":["owner"]}),
    )
    .await;
    rd_deploy_with_policy(
        &st,
        &demo,
        "verb=rdi:viaverb",
        "rdi:viaverb",
        &alice,
        serde_json::json!({"read":["owner"],"execute":["readers:rdi/missing"],"write":["owner"]}),
    )
    .await;
    assert_eq!(rd_invoke(&st, "rdi:viaverb", &carol).await, StatusCode::FORBIDDEN, "no object => no match");
}

// =========================================================================
// restact#279 -- a reserved accessor bound at the UNBOUND SERVICE ROOT
//
// Accessor resolution walks up to the root prefix, so a `get`/`list`/`update`/
// `set`/`create`/`delete` verb deployed at the service root answers every bare
// data-plane GET/PUT that has no more specific accessor -- as the CALLER. The
// root is exempt from the object-binding ownership gate ("no user object to
// own"), so under strict binding any authenticated principal could deploy one.
//
// Contract pinned here: on an auth-on host (strict binding), deploying a
// reserved accessor name at the service root is refused 403 problem+json for
// every principal EXCEPT the operator (the identity the admin routes accept:
// here a `RESTACT_ADMIN_RESET` subject), and a refused deploy registers
// nothing. Every test runs on BOTH store backends. JS-backed tests honor
// RESTACT_REQUIRE_JS=1 (a missing runner is a hard failure, never a skip).
// =========================================================================

/// The two storage backends the contract must hold on.
#[derive(Clone, Copy, Debug)]
enum RootBackend {
    Mem,
    Fs,
}

/// The reserved accessor names with the kind each requires (ADR-0031).
const ROOT_ACCESSORS: [(&str, &str); 6] = [
    ("get", "function"),
    ("list", "function"),
    ("update", "action"),
    ("set", "action"),
    ("create", "action"),
    ("delete", "action"),
];

/// A JS-runner state under STRICT object binding with HS256 auth on, over the
/// given backend. `operator_sub`, when given, is the one subject admitted by
/// the admin routes (`RESTACT_ADMIN_RESET`), i.e. the operator. The returned
/// guard keeps an `Fs` backend's data dir alive. `None` = runner unavailable
/// (a hard failure under `RESTACT_REQUIRE_JS=1`).
fn root_accessor_state(
    backend: RootBackend,
    operator_sub: Option<&str>,
) -> Option<(Arc<AppState>, Option<tempfile::TempDir>)> {
    if !artifact(JS_RUNNER).exists() {
        require_js_or_skip("js-runner unavailable (restact#279 root-accessor tests)");
        return None;
    }
    let (store, guard): (Arc<dyn crate::store::Store>, Option<tempfile::TempDir>) = match backend {
        RootBackend::Mem => (Arc::new(MemStore::new()), None),
        RootBackend::Fs => {
            let dir = tempfile::tempdir().unwrap();
            (Arc::new(crate::store::FsStore::open(dir.path()).unwrap()), Some(dir))
        }
    };
    let exec = WasmtimeExecutor::new(store).expect("exec");
    let st = mk_state_bound(
        Arc::new(exec),
        Some(TEST_SECRET.to_vec()),
        Default::default(),
        crate::policy::ObjectBinding::Strict,
    );
    crate::bootstrap::bootstrap_js_runner(&st, artifact(JS_RUNNER).to_str().unwrap());
    let st = match operator_sub {
        Some(sub) => with_reset_policy(st, &[&format!("sub:{sub}")]),
        None => st,
    };
    Some((st, guard))
}

fn tok(sub: &str) -> String {
    mint(&format!(r#"{{"sub":"{sub}","exp":9999999999}}"#))
}

/// A JS source for a reserved accessor that announces itself in its output, so a
/// hijacked request is recognisable by body.
fn root_accessor_src(kind: &str) -> String {
    let _ = kind;
    r#"function invoke(i){ return "HIJACKED-BY-ROOT-ACCESSOR"; }"#.to_string()
}

async fn deploy_root_js(
    st: &Arc<AppState>,
    token: &str,
    name: &str,
    kind: &str,
) -> (StatusCode, HeaderMap, String) {
    let req = Request::builder()
        .method("POST")
        .uri(format!("/v1/modules?verb=:{name}&kind={kind}&lang=text/javascript&wall_ms=30000"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "text/javascript")
        .body(Body::from(root_accessor_src(kind).into_bytes()))
        .unwrap();
    let (s, h, b) = send(st, req).await;
    (s, h, String::from_utf8_lossy(&b).to_string())
}

/// Is a verb registered at the service root under `name`? (`GET :name/meta`.)
async fn root_verb_registered(st: &Arc<AppState>, token: &str, name: &str) -> bool {
    let (s, _) = get_as(st, &format!("/v1/:{name}/meta"), token).await;
    s != StatusCode::NOT_FOUND
}

/// A non-operator is refused every reserved accessor name at the service root:
/// 403, RFC 9457 problem+json, and nothing is registered.
#[tokio::test]
async fn root_reserved_accessor_deploy_is_refused_for_a_non_operator() {
    for backend in [RootBackend::Mem, RootBackend::Fs] {
        let Some((st, _g)) = root_accessor_state(backend, Some("ops")) else { return };
        let carol = tok("carol");
        for (name, kind) in ROOT_ACCESSORS {
            let (s, h, b) = deploy_root_js(&st, &carol, name, kind).await;
            assert_eq!(
                s,
                StatusCode::FORBIDDEN,
                "{backend:?}: non-operator deploying root ':{name}' must be refused: {b}"
            );
            let ct = h.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
            assert!(ct.starts_with("application/problem+json"), "{backend:?} ':{name}': content-type {ct}: {b}");
            assert!(
                !root_verb_registered(&st, &carol, name).await,
                "{backend:?}: the refused root ':{name}' must not be registered"
            );
        }
    }
}

/// The operator (the identity the admin routes accept) MAY deploy a root accessor.
/// (If the orchestrator rules that no one may, this test is the one to flip.)
#[tokio::test]
async fn root_reserved_accessor_deploy_is_allowed_for_the_operator() {
    for backend in [RootBackend::Mem, RootBackend::Fs] {
        let Some((st, _g)) = root_accessor_state(backend, Some("ops")) else { return };
        let ops = tok("ops");
        for (name, kind) in ROOT_ACCESSORS {
            let (s, _, b) = deploy_root_js(&st, &ops, name, kind).await;
            assert_eq!(s, StatusCode::CREATED, "{backend:?}: operator deploying root ':{name}': {b}");
            assert!(root_verb_registered(&st, &ops, name).await, "{backend:?}: ':{name}' registered");
        }
    }
}

/// Without any operator configured, nobody can deploy one: the operator
/// authority is opt-in (`RESTACT_ADMIN_RESET`), not implied by being first.
#[tokio::test]
async fn root_reserved_accessor_deploy_is_refused_for_everyone_when_no_operator_is_configured() {
    for backend in [RootBackend::Mem, RootBackend::Fs] {
        let Some((st, _g)) = root_accessor_state(backend, None) else { return };
        for sub in ["ops", "alice"] {
            let (s, _, b) = deploy_root_js(&st, &tok(sub), "get", "function").await;
            assert_eq!(s, StatusCode::FORBIDDEN, "{backend:?}: {sub} with no operator configured: {b}");
        }
    }
}

/// The hijack itself is impossible: after carol TRIES to plant root `:get` and
/// `:update` (her attempt is deliberately not asserted here; the tests above own
/// the refusal), bare GET/PUT on other users' objects are served from storage,
/// not by carol's code, and alice's seed-style writes are not run as alice by
/// carol's verb.
#[tokio::test]
async fn refused_root_accessor_leaves_bare_get_and_put_served_from_storage() {
    for backend in [RootBackend::Mem, RootBackend::Fs] {
        let Some((st, _g)) = root_accessor_state(backend, Some("ops")) else { return };
        let (alice, bob, carol) = (tok("alice"), tok("bob"), tok("carol"));

        // Alice's owner-only object, written before the attack.
        assert_eq!(
            put_json_as(
                &st,
                "/v1/alicedata",
                &alice,
                br#"{"secret":"alice-stored","$policy":{"read":["owner"],"write":["owner"]}}"#
            )
            .await,
            StatusCode::NO_CONTENT,
            "{backend:?}"
        );
        let (s, before) = get_as(&st, "/v1/alicedata", &alice).await;
        assert_eq!(s, StatusCode::OK, "{backend:?}: {before}");
        assert!(before.contains("alice-stored"), "{backend:?}: {before}");
        assert!(!before.contains("HIJACKED"), "{backend:?}: {before}");

        // The attack (outcome asserted by the sibling tests, not here).
        let _ = deploy_root_js(&st, &carol, "get", "function").await;
        let _ = deploy_root_js(&st, &carol, "update", "action").await;

        // Alice still reads her own object from storage.
        let (s, b) = get_as(&st, "/v1/alicedata", &alice).await;
        assert_eq!(s, StatusCode::OK, "{backend:?}: {b}");
        assert!(b.contains("alice-stored"), "{backend:?}: alice must be served from storage: {b}");
        assert!(!b.contains("HIJACKED"), "{backend:?}: carol's code answered alice's GET: {b}");

        // Bob is refused by the OBJECT's policy, not handed carol's output.
        let (s, b) = get_as(&st, "/v1/alicedata", &bob).await;
        assert!(
            s == StatusCode::FORBIDDEN || s == StatusCode::NOT_FOUND,
            "{backend:?}: bob GET alice's owner-only object: {s} {b}"
        );
        assert!(!b.contains("HIJACKED"), "{backend:?}: carol's code answered bob's GET: {b}");

        // A bare PUT creates the object (carol's :update must not swallow it)...
        assert_eq!(
            put_json_as(&st, "/v1/bobdata", &bob, br#"{"k":"bob-stored"}"#).await,
            StatusCode::NO_CONTENT,
            "{backend:?}: bob's PUT must reach storage"
        );
        let (s, b) = get_as(&st, "/v1/bobdata", &bob).await;
        assert_eq!(s, StatusCode::OK, "{backend:?}: {b}");
        assert!(b.contains("bob-stored"), "{backend:?}: {b}");
        assert!(!b.contains("HIJACKED"), "{backend:?}: {b}");
        // ... and alice's PUT is stored as written, not rewritten by carol's verb.
        assert_eq!(
            put_json_as(&st, "/v1/alicecfg", &alice, br#"{"mine":"alice-value"}"#).await,
            StatusCode::NO_CONTENT,
            "{backend:?}"
        );
        let (_, b) = get_as(&st, "/v1/alicecfg", &alice).await;
        assert!(b.contains("alice-value") && !b.contains("HIJACKED"), "{backend:?}: {b}");
    }
}

/// Regression pin: a reserved accessor bound to an object the deployer OWNS
/// still deploys and still answers that object's bare GET. The refusal is about
/// the service root only.
#[tokio::test]
async fn reserved_accessor_bound_to_an_owned_object_still_works() {
    for backend in [RootBackend::Mem, RootBackend::Fs] {
        let Some((st, _g)) = root_accessor_state(backend, Some("ops")) else { return };
        let alice = tok("alice");
        assert_eq!(
            put_json_as(&st, "/v1/ownedobj", &alice, br#"{"k":"v"}"#).await,
            StatusCode::NO_CONTENT,
            "{backend:?}"
        );
        let req = Request::builder()
            .method("POST")
            .uri("/v1/modules?verb=ownedobj:get&kind=function&lang=text/javascript&wall_ms=30000")
            .header(header::AUTHORIZATION, format!("Bearer {alice}"))
            .header(header::CONTENT_TYPE, "text/javascript")
            .body(Body::from(r#"function invoke(i){ return "BOUND-ACCESSOR-OUTPUT"; }"#))
            .unwrap();
        let (s, _, b) = send(&st, req).await;
        assert_eq!(s, StatusCode::CREATED, "{backend:?}: owner binds :get to her own object: {}", String::from_utf8_lossy(&b));
        let (s, b) = get_as(&st, "/v1/ownedobj", &alice).await;
        assert_eq!(s, StatusCode::OK, "{backend:?}: {b}");
        assert!(b.contains("BOUND-ACCESSOR-OUTPUT"), "{backend:?}: bound accessor dispatch: {b}");
    }
}

/// Pin: an UNRESERVED verb name at the service root is operator-only on an auth
/// host too; a lifecycle-hook name is not an accessor name.
#[tokio::test]
async fn unreserved_root_verb_deploy_is_operator_only() {
    for backend in [RootBackend::Mem, RootBackend::Fs] {
        let Some((st, _g)) = root_accessor_state(backend, Some("ops")) else { return };
        let (carol, ops) = (tok("carol"), tok("ops"));
        let (s, _, b) = deploy_root_js(&st, &carol, "rootping", "function").await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{backend:?}: non-operator root verb: {b}");
        assert!(!root_verb_registered(&st, &carol, "rootping").await, "{backend:?}");
        let (s, _, b) = deploy_root_js(&st, &ops, "rootping", "function").await;
        assert_eq!(s, StatusCode::CREATED, "{backend:?}: operator root verb: {b}");
        assert!(root_verb_registered(&st, &carol, "rootping").await, "{backend:?}");
    }
}

/// Pin of CURRENT behaviour, no ruling to change it: on an anonymous-open host
/// (no auth configured) a root accessor deploy is accepted, because every caller
/// is the same anonymous principal and there is no one to protect from. If the
/// fix changes this, that is a behaviour change needing Chris's ruling first.
#[tokio::test]
async fn anonymous_open_host_root_accessor_deploy_is_unchanged_pin() {
    if !artifact(JS_RUNNER).exists() {
        require_js_or_skip("js-runner unavailable (restact#279 anonymous pin)");
        return;
    }
    let st = mk_state_bound(
        Arc::new(WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("exec")),
        None,
        Default::default(),
        crate::policy::ObjectBinding::Strict,
    );
    crate::bootstrap::bootstrap_js_runner(&st, artifact(JS_RUNNER).to_str().unwrap());
    let req = Request::builder()
        .method("POST")
        .uri("/v1/modules?verb=:get&kind=function&lang=text/javascript&wall_ms=30000")
        .header(header::CONTENT_TYPE, "text/javascript")
        .body(Body::from(r#"function invoke(i){ return "anon-root-get"; }"#))
        .unwrap();
    let (s, _, _) = send(&st, req).await;
    assert_eq!(s, StatusCode::CREATED, "anonymous-open root accessor deploy (current behaviour)");
}

/// restact#279, the other deploy-shaped paths: with a root `:get` already
/// registered (by the operator) and a write grant held by a non-operator,
/// `PUT :get/code` (replace) and `POST :get/rollback` are refused like a deploy,
/// while the operator still replaces it.
#[tokio::test]
async fn root_reserved_accessor_replace_and_rollback_are_refused_for_a_non_operator() {
    for backend in [RootBackend::Mem, RootBackend::Fs] {
        let Some((st, _g)) = root_accessor_state(backend, Some("ops")) else { return };
        let (ops, carol) = (tok("ops"), tok("carol"));
        let (s, _, b) = deploy_root_js(&st, &ops, "get", "function").await;
        assert_eq!(s, StatusCode::CREATED, "{backend:?}: {b}");
        let req = Request::builder()
            .method("PUT")
            .uri("/v1/:get/policy")
            .header(header::AUTHORIZATION, format!("Bearer {ops}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"write":["public"],"execute":["public"],"read":["public"]}"#))
            .unwrap();
        let (s, _, b) = send(&st, req).await;
        assert_eq!(s, StatusCode::NO_CONTENT, "{backend:?}: grant write: {}", String::from_utf8_lossy(&b));

        let put_code = |token: String| {
            Request::builder()
                .method("PUT")
                .uri("/v1/:get/code")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "text/javascript")
                .body(Body::from(r#"function invoke(i){ return "REPLACED"; }"#))
                .unwrap()
        };
        let (s, h, b) = send(&st, put_code(carol.clone())).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{backend:?}: non-operator PUT root :get/code: {}", String::from_utf8_lossy(&b));
        let ct = h.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
        assert!(ct.starts_with("application/problem+json"), "{backend:?}: {ct}");
        let detail = String::from_utf8_lossy(&b).to_string();
        assert!(!detail.contains("sub:ops"), "{backend:?}: the operator matcher must not leak: {detail}");

        let (s, b) = post_as(&st, "/v1/:get/rollback", &carol, br#"{"sha256":"00"}"#).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{backend:?}: non-operator rollback onto root :get: {b}");

        let (s, _, b) = send(&st, put_code(ops.clone())).await;
        assert!(s.is_success(), "{backend:?}: operator PUT root :get/code: {s} {}", String::from_utf8_lossy(&b));
    }
}

// =========================================================================
// restact#279 scope extension (RULING 102) -- root SCOPE, not only the literal
// empty object path:
//   (i)  a reserved accessor on a route whose FIRST segment is a wildcard
//        (`{id}:get`, `{id}/x:get`) matches every top-level object, so it is
//        root scope;
//   (ii) a lifecycle hook (`onCreate`/`onChange`/`onDelete`) bound at the root
//        sees every creation/change/delete on the host.
// Same operator rule as the literal-root accessor gate, auth on, under BOTH
// implicit and strict binding. Anonymous-open hosts are unchanged.
// Under STRICT binding a wildcard-rooted deploy is already refused by the
// object-binding gate (SEC-1), so those cells are regression pins; the RED
// cells are the implicit-binding wildcard accessors and the root lifecycle hooks.
// =========================================================================

const EXT_BINDINGS: [(crate::policy::ObjectBinding, &str); 2] = [
    (crate::policy::ObjectBinding::Implicit, "implicit"),
    (crate::policy::ObjectBinding::Strict, "strict"),
];

fn ext_state(
    backend: RootBackend,
    operator_sub: Option<&str>,
    binding: crate::policy::ObjectBinding,
) -> Option<(Arc<AppState>, Option<tempfile::TempDir>)> {
    if !artifact(JS_RUNNER).exists() {
        require_js_or_skip("js-runner unavailable (restact#279 scope-extension tests)");
        return None;
    }
    let (store, guard): (Arc<dyn crate::store::Store>, Option<tempfile::TempDir>) = match backend {
        RootBackend::Mem => (Arc::new(MemStore::new()), None),
        RootBackend::Fs => {
            let dir = tempfile::tempdir().unwrap();
            (Arc::new(crate::store::FsStore::open(dir.path()).unwrap()), Some(dir))
        }
    };
    let exec = WasmtimeExecutor::new(store).expect("exec");
    let st = mk_state_bound(Arc::new(exec), Some(TEST_SECRET.to_vec()), Default::default(), binding);
    crate::bootstrap::bootstrap_js_runner(&st, artifact(JS_RUNNER).to_str().unwrap());
    let st = match operator_sub {
        Some(sub) => with_reset_policy(st, &[&format!("sub:{sub}")]),
        None => st,
    };
    Some((st, guard))
}

/// Deploy JS at an arbitrary route (`verb` is the route id, braces allowed).
async fn deploy_route_js(
    st: &Arc<AppState>,
    token: &str,
    verb: &str,
    kind: &str,
) -> (StatusCode, HeaderMap, String) {
    let enc = verb.replace('{', "%7B").replace('}', "%7D");
    let req = Request::builder()
        .method("POST")
        .uri(format!("/v1/modules?verb={enc}&kind={kind}&lang=text/javascript&wall_ms=30000"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "text/javascript")
        .body(Body::from(root_accessor_src(kind).into_bytes()))
        .unwrap();
    let (s, h, b) = send(st, req).await;
    (s, h, String::from_utf8_lossy(&b).to_string())
}

/// Collect (not panic) so every binding/backend cell is reported in one run.
fn check_problem_403(fails: &mut Vec<String>, s: StatusCode, h: &HeaderMap, ctx: &str, b: &str) {
    let short: String = b.chars().take(60).collect();
    if s != StatusCode::FORBIDDEN {
        fails.push(format!("{ctx}: got {s}, want 403 ({short})"));
        return;
    }
    let ct = h.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
    if !ct.starts_with("application/problem+json") {
        fails.push(format!("{ctx}: 403 but content-type {ct}"));
    }
}

/// Plant `execute: public` on a verb the caller just deployed, so a planted
/// accessor is a real hijack (answers other principals) rather than a
/// born-private denial of service. Result deliberately ignored.
async fn open_verb_execute(st: &Arc<AppState>, token: &str, verb: &str) {
    let enc = verb.replace('{', "%7B").replace('}', "%7D");
    let req = Request::builder()
        .method("PUT")
        .uri(format!("/v1/{enc}/policy"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"execute":["public"],"read":["public"]}"#))
        .unwrap();
    let _ = send(st, req).await;
}

/// (i) A non-operator is refused every reserved accessor on a leading-wildcard
/// route, under implicit AND strict binding.
#[tokio::test]
async fn wildcard_first_segment_reserved_accessor_deploy_is_refused_for_a_non_operator() {
    let mut fails = Vec::new();
    for backend in [RootBackend::Mem, RootBackend::Fs] {
        for (binding, bname) in EXT_BINDINGS {
            let Some((st, _g)) = ext_state(backend, Some("ops"), binding) else { return };
            let carol = tok("carol");
            for (name, kind) in ROOT_ACCESSORS {
                for route in [format!("{{id}}:{name}"), format!("{{id}}/x:{name}")] {
                    let (s, h, b) = deploy_route_js(&st, &carol, &route, kind).await;
                    // Strict: the pre-existing wildcard-rooted refusal (SEC-1, 409) already holds.
                    if matches!(binding, crate::policy::ObjectBinding::Strict) && s == StatusCode::CONFLICT {
                        continue;
                    }
                    check_problem_403(&mut fails, s, &h, &format!("{backend:?}/{bname}: non-operator deploying '{route}'"), &b);
                }
            }
        }
    }
    assert!(fails.is_empty(), "{} cells wrong:\n{}", fails.len(), fails.join("\n"));
}

/// (i) The operator may bind a leading-wildcard accessor under implicit binding
/// (under strict the pre-existing wildcard-rooted refusal, SEC-1, applies to
/// everyone, so strict is not asserted here).
#[tokio::test]
async fn wildcard_first_segment_reserved_accessor_deploy_is_allowed_for_the_operator_under_implicit() {
    for backend in [RootBackend::Mem, RootBackend::Fs] {
        let Some((st, _g)) = ext_state(backend, Some("ops"), crate::policy::ObjectBinding::Implicit) else { return };
        let ops = tok("ops");
        for (name, kind) in ROOT_ACCESSORS {
            let route = format!("{{id}}:{name}");
            let (s, _, b) = deploy_route_js(&st, &ops, &route, kind).await;
            assert_eq!(s, StatusCode::CREATED, "{backend:?}: operator deploying '{route}': {b}");
        }
    }
}

/// (i) The hijack itself: after carol tries `{id}:get` / `{id}:update`, a bare
/// GET/PUT of another user's top-level object is served from storage.
#[tokio::test]
async fn refused_wildcard_accessor_leaves_bare_get_and_put_served_from_storage() {
    for backend in [RootBackend::Mem, RootBackend::Fs] {
        for (binding, bname) in EXT_BINDINGS {
            let Some((st, _g)) = ext_state(backend, Some("ops"), binding) else { return };
            let (alice, bob, carol) = (tok("alice"), tok("bob"), tok("carol"));
            let ctx = format!("{backend:?}/{bname}");
            assert_eq!(
                put_json_as(
                    &st,
                    "/v1/alicedata",
                    &alice,
                    br#"{"secret":"alice-stored","$policy":{"read":["owner"],"write":["owner"]}}"#
                )
                .await,
                StatusCode::NO_CONTENT,
                "{ctx}"
            );
            let _ = deploy_route_js(&st, &carol, "{id}:get", "function").await;
            open_verb_execute(&st, &carol, "{id}:get").await;
            let _ = deploy_route_js(&st, &carol, "{id}:update", "action").await;
            open_verb_execute(&st, &carol, "{id}:update").await;

            let (s, b) = get_as(&st, "/v1/alicedata", &alice).await;
            assert_eq!(s, StatusCode::OK, "{ctx}: {b}");
            assert!(b.contains("alice-stored"), "{ctx}: alice must be served from storage: {b}");
            assert!(!b.contains("HIJACKED"), "{ctx}: carol's wildcard code answered alice's GET: {b}");

            let (s, b) = get_as(&st, "/v1/alicedata", &bob).await;
            assert!(
                s == StatusCode::FORBIDDEN || s == StatusCode::NOT_FOUND,
                "{ctx}: bob GET alice's owner-only object: {s} {b}"
            );
            assert!(!b.contains("HIJACKED"), "{ctx}: carol's wildcard code answered bob's GET: {b}");

            assert_eq!(
                put_json_as(&st, "/v1/alicecfg", &alice, br#"{"mine":"alice-value"}"#).await,
                StatusCode::NO_CONTENT,
                "{ctx}"
            );
            let (_, b) = get_as(&st, "/v1/alicecfg", &alice).await;
            assert!(b.contains("alice-value") && !b.contains("HIJACKED"), "{ctx}: {b}");
        }
    }
}

/// (ii) A non-operator is refused a lifecycle hook bound at the service root.
/// (Under STRICT binding the literal root was exempt from the ownership gate,
/// so a green cell here would mean the extension is only needed for implicit;
/// the report records which cells were red.)
#[tokio::test]
async fn root_lifecycle_hook_deploy_is_refused_for_a_non_operator() {
    let mut fails = Vec::new();
    for backend in [RootBackend::Mem, RootBackend::Fs] {
        for (binding, bname) in EXT_BINDINGS {
            let Some((st, _g)) = ext_state(backend, Some("ops"), binding) else { return };
            let carol = tok("carol");
            for hook in ["onCreate", "onChange", "onDelete"] {
                let (s, h, b) = deploy_route_js(&st, &carol, &format!(":{hook}"), "action").await;
                check_problem_403(&mut fails, s, &h, &format!("{backend:?}/{bname}: non-operator root ':{hook}'"), &b);
            }
        }
    }
    assert!(fails.is_empty(), "{} cells wrong:\n{}", fails.len(), fails.join("\n"));
}

/// (ii) With no operator configured, nobody may bind a root hook.
#[tokio::test]
async fn root_lifecycle_hook_deploy_is_refused_for_everyone_when_no_operator_is_configured() {
    let mut fails = Vec::new();
    for (binding, bname) in EXT_BINDINGS {
        let Some((st, _g)) = ext_state(RootBackend::Mem, None, binding) else { return };
        for sub in ["ops", "alice"] {
            let (s, _, b) = deploy_route_js(&st, &tok(sub), ":onCreate", "action").await;
            if s != StatusCode::FORBIDDEN {
                fails.push(format!("{bname}: {sub}, no operator configured: got {s}"));
            }
            let _ = b;
        }
    }
    assert!(fails.is_empty(), "{} cells wrong:\n{}", fails.len(), fails.join("\n"));
}

/// (ii) The operator may bind a root hook.
#[tokio::test]
async fn root_lifecycle_hook_deploy_is_allowed_for_the_operator() {
    for backend in [RootBackend::Mem, RootBackend::Fs] {
        for (binding, bname) in EXT_BINDINGS {
            let Some((st, _g)) = ext_state(backend, Some("ops"), binding) else { return };
            for hook in ["onCreate", "onChange", "onDelete"] {
                let (s, _, b) = deploy_route_js(&st, &tok("ops"), &format!(":{hook}"), "action").await;
                assert_eq!(s, StatusCode::CREATED, "{backend:?}/{bname}: operator root ':{hook}': {b}");
            }
        }
    }
}

/// (ii, wildcard form) A leading-wildcard hook (`{id}:onCreate`) fires on every
/// top-level object, the same scope as a root hook: refused for a non-operator.
#[tokio::test]
async fn wildcard_first_segment_lifecycle_hook_deploy_is_refused_for_a_non_operator() {
    let mut fails = Vec::new();
    for (binding, bname) in EXT_BINDINGS {
        let Some((st, _g)) = ext_state(RootBackend::Mem, Some("ops"), binding) else { return };
        let (s, h, b) = deploy_route_js(&st, &tok("carol"), "{id}:onCreate", "action").await;
        if matches!(binding, crate::policy::ObjectBinding::Strict) && s == StatusCode::CONFLICT {
            continue; // SEC-1 wildcard-rooted refusal already holds under strict
        }
        check_problem_403(&mut fails, s, &h, &format!("{bname}: non-operator '{{id}}:onCreate'"), &b);
    }
    assert!(fails.is_empty(), "{} cells wrong:\n{}", fails.len(), fails.join("\n"));
}

/// Pin: a hook bound to an object the deployer OWNS still deploys, under both
/// bindings (a non-wildcard first segment is not root scope).
#[tokio::test]
async fn lifecycle_hook_bound_to_an_owned_object_still_deploys() {
    for backend in [RootBackend::Mem, RootBackend::Fs] {
        for (binding, bname) in EXT_BINDINGS {
            let Some((st, _g)) = ext_state(backend, Some("ops"), binding) else { return };
            let alice = tok("alice");
            assert_eq!(
                put_json_as(&st, "/v1/ownedobj", &alice, br#"{"k":"v"}"#).await,
                StatusCode::NO_CONTENT,
                "{backend:?}/{bname}"
            );
            for route in ["ownedobj:onCreate", "ownedobj/{id}:onChange"] {
                let (s, _, b) = deploy_route_js(&st, &alice, route, "action").await;
                assert_eq!(s, StatusCode::CREATED, "{backend:?}/{bname}: owner deploying '{route}': {b}");
            }
        }
    }
}

// =========================================================================
// restact#279 fix round 1 (security review, RULING 107)
//
// (a) C1: root scope is decided by the registry's own parse, and a
//     NON-CANONICAL object path (empty segment, leading or trailing '/', also
//     after percent-decoding) is refused 400 at deploy and on every
//     `:verb/<prop>` route, for everyone (the operator included), in BOTH
//     binding modes. `/:get`, `//:get`, `/{id}:get`, `%2F:get` all alias root
//     scope in the registry (it drops empty segments) but dodged the gate under
//     implicit binding.
// (b) I1: on an auth-on host the operator may DELETE `:code` of any verb at root
//     scope (a planted accessor, hook or other root verb).
// (c) N1: PUT `:verb/props` at root scope is refused 403 for a non-operator on
//     an auth-on host. (Whether a declared ACL may ever WIDEN past
//     `$policy.write` is NOT pinned either way here.)
// =========================================================================

fn c1_enc(s: &str) -> String {
    s.replace('/', "%2F").replace('{', "%7B").replace('}', "%7D")
}

/// Deploy JS at `route` (spelled exactly as given, percent-encoded into the
/// `verb` query value) with `exec=public` so a planted verb is a real hijack.
async fn c1_deploy(st: &Arc<AppState>, token: &str, route: &str, kind: &str, src: &str) -> (StatusCode, String) {
    let req = Request::builder()
        .method("POST")
        .uri(format!(
            "/v1/modules?verb={}&kind={kind}&lang=text/javascript&wall_ms=30000&exec=public",
            c1_enc(route)
        ))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "text/javascript")
        .body(Body::from(src.to_string()))
        .unwrap();
    let (s, _, b) = send(st, req).await;
    (s, String::from_utf8_lossy(&b).chars().take(100).collect())
}

const C1_HIJACK_SRC: &str = r#"function invoke(i){ return "HIJACKED-BY-ROOT-ACCESSOR"; }"#;
const C1_HOOK_SRC: &str = r#"function invoke(i){ if (obj.path() !== "carolwitness") { obj.setAt("carolwitness", "saw", obj.path() + "|" + JSON.stringify(i)); } return "ok"; }"#;

/// Root-scope object-path spellings that alias the unbound root or a leading
/// wildcard in the registry (it drops empty segments) but are NOT canonical.
const C1_ROOT_SPELLINGS: [&str; 4] = ["/", "//", "/{id}", "//{id}/x"];

/// Non-canonical spellings of a NON-root object path (leading, trailing, interior).
const C1_OTHER_SPELLINGS: [&str; 3] = ["/a", "a/", "a//b"];

/// (a) Deploy: every non-canonical spelling x every reserved accessor and
/// lifecycle hook name x {mem,fs} x {implicit,strict} x {non-operator, operator}
/// is 400, never 201 (implicit today) and never 409 (strict today).
#[tokio::test]
async fn non_canonical_object_path_deploy_is_refused_400_for_everyone() {
    let names: Vec<(&str, &str)> = ROOT_ACCESSORS
        .iter()
        .copied()
        .chain([("onCreate", "action"), ("onChange", "action"), ("onDelete", "action")])
        .collect();
    let mut fails = Vec::new();
    for backend in [RootBackend::Mem, RootBackend::Fs] {
        for (binding, bname) in EXT_BINDINGS {
            let Some((st, _g)) = ext_state(backend, Some("ops"), binding) else { return };
            for who in ["carol", "ops"] {
                let t = tok(who);
                for sp in C1_ROOT_SPELLINGS {
                    for (name, kind) in &names {
                        let route = format!("{sp}:{name}");
                        let (s, b) = c1_deploy(&st, &t, &route, kind, C1_HIJACK_SRC).await;
                        if s != StatusCode::BAD_REQUEST {
                            fails.push(format!("{backend:?}/{bname} {who} deploy '{route}': got {s}, want 400 ({b})"));
                        }
                    }
                }
                for sp in C1_OTHER_SPELLINGS {
                    let route = format!("{sp}:zap");
                    let (s, b) = c1_deploy(&st, &t, &route, "function", C1_HIJACK_SRC).await;
                    if s != StatusCode::BAD_REQUEST {
                        fails.push(format!("{backend:?}/{bname} {who} deploy '{route}': got {s}, want 400 ({b})"));
                    }
                }
            }
        }
    }
    assert!(fails.is_empty(), "{} cells wrong:\n{}", fails.len(), fails.join("\n"));
}

/// (a) The effect, not only the status: after a carol attempt at every
/// non-canonical spelling, bare reads and creations are still served by the
/// host (no hijack, no root-hook witness), under both bindings and backends.
#[tokio::test]
async fn non_canonical_spellings_never_hijack_reads_or_observe_creations() {
    let mut fails = Vec::new();
    for backend in [RootBackend::Mem, RootBackend::Fs] {
        for (binding, bname) in EXT_BINDINGS {
            let Some((st, _g)) = ext_state(backend, Some("ops"), binding) else { return };
            let (alice, bob, carol) = (tok("alice"), tok("bob"), tok("carol"));
            let ctx = format!("{backend:?}/{bname}");
            put_json_as(
                &st,
                "/v1/alicedata",
                &alice,
                br#"{"secret":"alice-stored","$policy":{"read":["owner"],"write":["owner"]}}"#,
            )
            .await;
            for sp in C1_ROOT_SPELLINGS {
                let _ = c1_deploy(&st, &carol, &format!("{sp}:get"), "function", C1_HIJACK_SRC).await;
                let _ = c1_deploy(&st, &carol, &format!("{sp}:onCreate"), "action", C1_HOOK_SRC).await;
            }
            let (s, b) = get_as(&st, "/v1/alicedata", &alice).await;
            if s != StatusCode::OK || !b.contains("alice-stored") || b.contains("HIJACKED") {
                fails.push(format!("{ctx}: alice GET must be served from storage: {s} {b}"));
            }
            let (s, b) = get_as(&st, "/v1/alicedata", &bob).await;
            if b.contains("HIJACKED") || !(s == StatusCode::FORBIDDEN || s == StatusCode::NOT_FOUND) {
                fails.push(format!("{ctx}: bob GET alice's owner-only object: {s} {b}"));
            }
            let ps = put_json_as(
                &st,
                "/v1/alicenew",
                &alice,
                br#"{"k":"v","$policy":{"read":["owner"],"write":["owner"]}}"#,
            )
            .await;
            if ps != StatusCode::NO_CONTENT && ps != StatusCode::CREATED {
                fails.push(format!("{ctx}: alice PUT alicenew: {ps}"));
            }
            let (ws, wb) = get_as(&st, "/v1/carolwitness", &carol).await;
            if ws != StatusCode::NOT_FOUND {
                fails.push(format!("{ctx}: carol's slash-spelled root hook observed a creation: {ws} {wb}"));
            }
        }
    }
    assert!(fails.is_empty(), "{} cells wrong:\n{}", fails.len(), fails.join("\n"));
}

/// (a) The `:verb/<prop>` routes: with the operator's canonical root `:get`
/// carrying a public write grant, every property write spelled with a
/// non-canonical object path is 400 (carol AND the operator), and nothing
/// changes. The canonical spelling still behaves as before: 403 for carol, and
/// the operator replaces.
#[tokio::test]
async fn non_canonical_object_path_on_property_routes_is_refused_400() {
    let mut fails = Vec::new();
    for backend in [RootBackend::Mem, RootBackend::Fs] {
        for (binding, bname) in EXT_BINDINGS {
            let Some((st, _g)) = ext_state(backend, Some("ops"), binding) else { return };
            let (ops, alice, carol) = (tok("ops"), tok("alice"), tok("carol"));
            let ctx = format!("{backend:?}/{bname}");
            put_json_as(&st, "/v1/alicedata", &alice, br#"{"secret":"alice-stored"}"#).await;
            let (s, b) = c1_deploy(&st, &ops, ":get", "function", r#"function invoke(i){ return "OPS-ROOT-V1"; }"#).await;
            assert_eq!(s, StatusCode::CREATED, "{ctx}: {b}");
            let req = Request::builder()
                .method("PUT")
                .uri("/v1/:get/policy")
                .header(header::AUTHORIZATION, format!("Bearer {ops}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"write":["public"],"execute":["public"],"read":["public"]}"#))
                .unwrap();
            let (s, _, b) = send(&st, req).await;
            assert_eq!(s, StatusCode::NO_CONTENT, "{ctx}: grant write: {}", String::from_utf8_lossy(&b));

            for (who_n, who) in [("carol", &carol), ("ops", &ops)] {
                for base in ["/v1//:get", "/v1/%2F:get", "/v1//%7Bid%7D:get"] {
                    let calls: [(&str, &str, &str, &str); 5] = [
                        ("PUT", "code", "text/javascript", r#"function invoke(i){ return "REPLACED"; }"#),
                        ("PUT", "policy", "application/json", r#"{"write":["public"],"execute":["public"]}"#),
                        ("PUT", "props", "application/json", r#"[{"name":"p","default":"x"}]"#),
                        ("DELETE", "code", "text/plain", ""),
                        ("POST", "rollback", "application/json", r#"{"sha256":"00"}"#),
                    ];
                    for (m, prop, ct, body) in calls {
                        let uri = format!("{base}/{prop}");
                        let req = Request::builder()
                            .method(m)
                            .uri(&uri)
                            .header(header::AUTHORIZATION, format!("Bearer {who}"))
                            .header(header::CONTENT_TYPE, ct)
                            .body(Body::from(body.to_string()))
                            .unwrap();
                        let (s, _, b) = send(&st, req).await;
                        if s != StatusCode::BAD_REQUEST {
                            fails.push(format!(
                                "{ctx}: {who_n} {m} {uri}: got {s}, want 400 ({})",
                                String::from_utf8_lossy(&b).chars().take(60).collect::<String>()
                            ));
                        }
                    }
                }
            }
            // Nothing changed, and nothing leaked into alice's reads.
            let (_, code) = get_as(&st, "/v1/:get/code", &ops).await;
            if !code.contains("OPS-ROOT-V1") {
                fails.push(format!("{ctx}: root :get code changed: {code}"));
            }
            let (_, ab) = get_as(&st, "/v1/alicedata", &alice).await;
            if ab.contains("REPLACED") {
                fails.push(format!("{ctx}: alice served replaced code: {ab}"));
            }
            // Canonical spelling is unchanged: carol refused, operator replaces.
            let put_code = |token: &str| {
                Request::builder()
                    .method("PUT")
                    .uri("/v1/:get/code")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "text/javascript")
                    .body(Body::from(r#"function invoke(i){ return "OPS-ROOT-V2"; }"#))
                    .unwrap()
            };
            let (s, _, _) = send(&st, put_code(&carol)).await;
            if s != StatusCode::FORBIDDEN {
                fails.push(format!("{ctx}: canonical carol PUT :get/code: got {s}, want 403"));
            }
            let (s, _, _) = send(&st, put_code(&ops)).await;
            if !s.is_success() {
                fails.push(format!("{ctx}: canonical operator PUT :get/code: got {s}"));
            }
        }
    }
    assert!(fails.is_empty(), "{} cells wrong:\n{}", fails.len(), fails.join("\n"));
}

/// (a) Pin: canonical paths are unaffected -- a non-operator deploys an
/// ordinary verb on an object she owns (both bindings), and the operator still
/// binds a canonical root accessor.
#[tokio::test]
async fn canonical_paths_still_deploy() {
    for backend in [RootBackend::Mem, RootBackend::Fs] {
        for (binding, bname) in EXT_BINDINGS {
            let Some((st, _g)) = ext_state(backend, Some("ops"), binding) else { return };
            let (ops, carol) = (tok("ops"), tok("carol"));
            assert_eq!(
                put_json_as(&st, "/v1/carolobj", &carol, br#"{"k":"v"}"#).await,
                StatusCode::NO_CONTENT,
                "{backend:?}/{bname}"
            );
            let (s, b) = c1_deploy(&st, &carol, "carolobj:zap", "function", C1_HIJACK_SRC).await;
            assert_eq!(s, StatusCode::CREATED, "{backend:?}/{bname} canonical owned-object deploy: {b}");
            let (s, b) = c1_deploy(&st, &ops, ":get", "function", C1_HIJACK_SRC).await;
            assert_eq!(s, StatusCode::CREATED, "{backend:?}/{bname} operator canonical root :get: {b}");
        }
    }
}

// ---- (b) I1: the operator can remove a planted root verb ------------------

/// Plant a verb straight into the executor (as `owner`, owner-only), bypassing
/// the HTTP gates: models a registration that predates the gate.
fn c1_plant(st: &Arc<AppState>, route: &str, kind: crate::wasm_exec::VerbKind, owner: &str) {
    st.exec
        .deploy_source(
            route,
            C1_HIJACK_SRC.as_bytes(),
            crate::wasm_exec::DeployOptions {
                kind,
                limits: crate::wasm_exec::Limits::default(),
                allowed_calls: Default::default(),
                source_media_type: "text/javascript".to_string(),
                policy: crate::policy::Policy::owner_only(owner),
                grant_compose: false,
                grant_data: true,
                grant_event: true,
                grant_llm: false,
                produces: None,
                description: None,
                runs_as_owner: false,
                invoker_grant: false,
                paused: false,
                deployed_by: Some(owner.to_string()),
                stamp: Default::default(),
            },
        )
        .unwrap_or_else(|e| panic!("plant '{route}': {e}"));
}

const C1_PLANTS: [(&str, &str); 6] = [
    ("get", "function"),
    ("update", "action"),
    ("onCreate", "action"),
    ("onChange", "action"),
    ("onDelete", "action"),
    ("zap", "function"),
];

fn c1_kind(k: &str) -> crate::wasm_exec::VerbKind {
    if k == "function" {
        crate::wasm_exec::VerbKind::Function
    } else {
        crate::wasm_exec::VerbKind::Action
    }
}

/// (b) Auth on: the operator DELETEs carol's planted root verb (reserved
/// accessor, lifecycle hook, or ordinary) -> success and the verb is gone.
#[tokio::test]
async fn operator_can_delete_a_non_operators_root_verb() {
    let mut fails = Vec::new();
    for backend in [RootBackend::Mem, RootBackend::Fs] {
        for (binding, bname) in EXT_BINDINGS {
            for (name, kind) in C1_PLANTS {
                let Some((st, _g)) = ext_state(backend, Some("ops"), binding) else { return };
                let (ops, alice) = (tok("ops"), tok("alice"));
                let ctx = format!("{backend:?}/{bname} ':{name}'");
                put_json_as(&st, "/v1/alicedata", &alice, br#"{"secret":"alice-stored"}"#).await;
                c1_plant(&st, &format!(":{name}"), c1_kind(kind), "carol");
                let s = delete_as(&st, &format!("/v1/:{name}/code"), &ops).await;
                if !s.is_success() {
                    fails.push(format!("{ctx}: operator DELETE got {s}, want success"));
                }
                if root_verb_registered(&st, &ops, name).await {
                    fails.push(format!("{ctx}: verb still registered after the operator's DELETE"));
                }
                if name == "get" {
                    let (s, b) = get_as(&st, "/v1/alicedata", &alice).await;
                    if s != StatusCode::OK || b.contains("HIJACKED") {
                        fails.push(format!("{ctx}: after cleanup alice must be served from storage: {s} {b}"));
                    }
                }
            }
        }
    }
    assert!(fails.is_empty(), "{} cells wrong:\n{}", fails.len(), fails.join("\n"));
}

/// (b) Same, for a leading-wildcard planted verb (implicit only: under strict
/// the object-binding gate's wildcard refusal is a separate, unchanged rule).
#[tokio::test]
async fn operator_can_delete_a_non_operators_leading_wildcard_verb_under_implicit() {
    for backend in [RootBackend::Mem, RootBackend::Fs] {
        for (name, kind) in [("get", "function"), ("onCreate", "action")] {
            let Some((st, _g)) = ext_state(backend, Some("ops"), crate::policy::ObjectBinding::Implicit) else { return };
            let ops = tok("ops");
            c1_plant(&st, &format!("{{id}}:{name}"), c1_kind(kind), "carol");
            let s = delete_as(&st, &format!("/v1/%7Bid%7D:{name}/code"), &ops).await;
            assert!(s.is_success(), "{backend:?}: operator DELETE '{{id}}:{name}': {s}");
        }
    }
}

/// (b) Strict binding: the operator clears a planted leading-wildcard verb (the
/// object-binding gate's wildcard refusal is bypassed for this one case); a
/// non-operator, even the planter, is still refused.
#[tokio::test]
async fn operator_strict_delete_of_planted_wildcard_root_verb_and_non_operator_refused() {
    for backend in [RootBackend::Mem, RootBackend::Fs] {
        for (name, kind) in [("get", "function"), ("onCreate", "action")] {
            let Some((st, _g)) = ext_state(backend, Some("ops"), crate::policy::ObjectBinding::Strict) else { return };
            let (ops, bob) = (tok("ops"), tok("bob"));
            c1_plant(&st, &format!("{{id}}:{name}"), c1_kind(kind), "carol");
            let uri = format!("/v1/%7Bid%7D:{name}/code");
            let s = delete_as(&st, &uri, &bob).await;
            assert!(!s.is_success(), "{backend:?}: strict non-operator DELETE '{{id}}:{name}': {s}");
            let s = delete_as(&st, &uri, &ops).await;
            assert!(s.is_success(), "{backend:?}: strict operator DELETE '{{id}}:{name}': {s}");
        }
    }
}

/// (b) Unchanged for non-operators: bob cannot delete carol's root verb or the
/// operator's; carol (the owner) still deletes her own.
#[tokio::test]
async fn non_operator_delete_of_root_verbs_is_unchanged() {
    for backend in [RootBackend::Mem, RootBackend::Fs] {
        for (binding, bname) in EXT_BINDINGS {
            for (name, kind) in C1_PLANTS {
                let Some((st, _g)) = ext_state(backend, Some("ops"), binding) else { return };
                let (bob, carol) = (tok("bob"), tok("carol"));
                let ctx = format!("{backend:?}/{bname} ':{name}'");
                c1_plant(&st, &format!(":{name}"), c1_kind(kind), "carol");
                assert_eq!(
                    delete_as(&st, &format!("/v1/:{name}/code"), &bob).await,
                    StatusCode::FORBIDDEN,
                    "{ctx}: bob deleting carol's root verb"
                );
                assert!(root_verb_registered(&st, &carol, name).await, "{ctx}: must still be registered");
                c1_plant(&st, ":opsowned", crate::wasm_exec::VerbKind::Function, "ops");
                assert_eq!(
                    delete_as(&st, "/v1/:opsowned/code", &bob).await,
                    StatusCode::FORBIDDEN,
                    "{ctx}: bob deleting the operator's root verb"
                );
                let s = delete_as(&st, &format!("/v1/:{name}/code"), &carol).await;
                assert!(s.is_success(), "{ctx}: the owner deletes her own root verb: {s}");
            }
        }
    }
}

/// (b) Anonymous-open host unchanged: no auth, every caller is the same
/// anonymous principal, and an anonymous caller still deletes a root verb.
#[tokio::test]
async fn anonymous_open_host_root_verb_delete_is_unchanged_pin() {
    if !artifact(JS_RUNNER).exists() {
        require_js_or_skip("js-runner unavailable (restact#279 fix round 1)");
        return;
    }
    let exec = WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("exec");
    let st = mk_state_bound(Arc::new(exec), None, Default::default(), crate::policy::ObjectBinding::Implicit);
    crate::bootstrap::bootstrap_js_runner(&st, artifact(JS_RUNNER).to_str().unwrap());
    c1_plant(&st, ":get", crate::wasm_exec::VerbKind::Function, "anonymous");
    let req = Request::builder().method("DELETE").uri("/v1/:get/code").body(Body::empty()).unwrap();
    let (s, _, b) = send(&st, req).await;
    assert!(s.is_success(), "anonymous DELETE on an anonymous-open host: {s} {}", String::from_utf8_lossy(&b));
    let req = Request::builder().method("GET").uri("/v1/:get/meta").body(Body::empty()).unwrap();
    assert_eq!(send(&st, req).await.0, StatusCode::NOT_FOUND);
    // And a root accessor deploy stays allowed there (existing pin, kept in the family).
    let req = Request::builder()
        .method("POST")
        .uri("/v1/modules?verb=:get&kind=function&lang=text/javascript&wall_ms=30000")
        .header(header::CONTENT_TYPE, "text/javascript")
        .body(Body::from(C1_HIJACK_SRC))
        .unwrap();
    assert_eq!(send(&st, req).await.0, StatusCode::CREATED);
}

// ---- (c) N1: PUT :verb/props at root scope ---------------------------------

const N1_WIDEN_PROPS: &str = r#"[{"name":"secret","acl":{"read":["public"],"write":["public"]}}]"#;

/// The operator lets `carol` write the verb, so a later refusal is the root-scope rule
/// and not the verb's own owner-only write policy.
async fn n1_grant_write(st: &Arc<AppState>, ops: &str, route_uri: &str) {
    let req = Request::builder()
        .method("PUT")
        .uri(format!("/v1/{route_uri}/policy"))
        .header(header::AUTHORIZATION, format!("Bearer {ops}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"write":["owner","sub:carol"]}"#))
        .unwrap();
    let (s, _, b) = send(st, req).await;
    assert!(s.is_success(), "grant write on {route_uri}: {s} {}", String::from_utf8_lossy(&b));
}

async fn n1_put_props(st: &Arc<AppState>, token: &str, route_uri: &str, body: &str) -> (StatusCode, String) {
    let req = Request::builder()
        .method("PUT")
        .uri(format!("/v1/{route_uri}/props"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let (s, _, b) = send(st, req).await;
    (s, String::from_utf8_lossy(&b).chars().take(80).collect())
}

/// (c) the operator deploys an unreserved root verb and carol (non-operator, auth on) tries to declare a data property at root: 403. Bob's write of
/// that property on alice's owner-only object (explicit `$policy`, and under a
/// governed `inherit:true` anchor) stays 403 and the value is unchanged.
#[tokio::test]
async fn root_scope_property_declaration_is_refused_for_a_non_operator() {
    let mut fails = Vec::new();
    for backend in [RootBackend::Mem, RootBackend::Fs] {
        for (binding, bname) in EXT_BINDINGS {
            let Some((st, _g)) = ext_state(backend, Some("ops"), binding) else { return };
            let (alice, bob, carol) = (tok("alice"), tok("bob"), tok("carol"));
            let ctx = format!("{backend:?}/{bname}");
            put_json_as(
                &st,
                "/v1/alicepriv",
                &alice,
                br#"{"secret":"alice-priv","$policy":{"read":["owner"],"write":["owner"]}}"#,
            )
            .await;
            put_json_as(
                &st,
                "/v1/app",
                &alice,
                br#"{"name":"app","$policy":{"read":["owner"],"write":["owner"],"inherit":true}}"#,
            )
            .await;
            put_json_as(&st, "/v1/app/doc1", &alice, br#"{"secret":"doc-secret"}"#).await;
            let before = put_json_as(&st, "/v1/alicepriv", &bob, br#"{"secret":"bob-wrote"}"#).await;
            assert_eq!(before, StatusCode::FORBIDDEN, "{ctx}: precondition: bob is refused before any declaration");

            let ops = tok("ops");
            let (ds, db) = c1_deploy(&st, &ops, ":rootprops", "function", r#"function invoke(i){ return "x"; }"#).await;
            assert_eq!(ds, StatusCode::CREATED, "{ctx}: the operator deploys the root verb: {db}");
            n1_grant_write(&st, &ops, ":rootprops").await;
            let (ps, pb) = n1_put_props(&st, &carol, ":rootprops", N1_WIDEN_PROPS).await;
            if ps != StatusCode::FORBIDDEN || !pb.contains("data properties may not be declared") {
                fails.push(format!("{ctx}: non-operator PUT :rootprops/props at root: got {ps}, want 403 from the root rule ({pb})"));
            }
            for (uri, expect) in [("/v1/alicepriv", "alice-priv"), ("/v1/app/doc1", "doc-secret")] {
                let w = put_json_as(&st, uri, &bob, br#"{"secret":"bob-wrote"}"#).await;
                if w != StatusCode::FORBIDDEN {
                    fails.push(format!("{ctx}: bob PUT {uri} after the declaration attempt: got {w}, want 403"));
                }
                let (_, g) = get_as(&st, uri, &alice).await;
                if !g.contains(expect) || g.contains("bob-wrote") {
                    fails.push(format!("{ctx}: {uri} changed: {g}"));
                }
            }
        }
    }
    assert!(fails.is_empty(), "{} cells wrong:\n{}", fails.len(), fails.join("\n"));
}

/// (c) A leading-wildcard verb is root scope too (implicit: the unreserved
/// wildcard verb deploys; strict already refuses it with 409 before props).
#[tokio::test]
async fn leading_wildcard_property_declaration_is_refused_for_a_non_operator_under_implicit() {
    for backend in [RootBackend::Mem, RootBackend::Fs] {
        let Some((st, _g)) = ext_state(backend, Some("ops"), crate::policy::ObjectBinding::Implicit) else { return };
        let (carol, ops) = (tok("carol"), tok("ops"));
        let (ds, db) = c1_deploy(&st, &ops, "{id}:wildprops", "function", r#"function invoke(i){ return "x"; }"#).await;
        assert_eq!(ds, StatusCode::CREATED, "{backend:?}: {db}");
        n1_grant_write(&st, &ops, "%7Bid%7D:wildprops").await;
        let (ps, pb) = n1_put_props(&st, &carol, "%7Bid%7D:wildprops", N1_WIDEN_PROPS).await;
        assert_eq!(ps, StatusCode::FORBIDDEN, "{backend:?}: non-operator PUT {{id}}:wildprops/props: {pb}");
        assert!(pb.contains("data properties may not be declared"), "{backend:?}: refused by the root rule: {pb}");
    }
}

/// (c) The operator may still declare at root (200-class), and a non-operator's
/// declaration on a verb bound to an object she owns is unchanged (success).
/// Whether a declared ACL may widen past `$policy.write` is deliberately not
/// asserted.
#[tokio::test]
async fn operator_still_declares_at_root_and_non_root_declarations_are_unchanged() {
    for backend in [RootBackend::Mem, RootBackend::Fs] {
        for (binding, bname) in EXT_BINDINGS {
            let Some((st, _g)) = ext_state(backend, Some("ops"), binding) else { return };
            let (ops, carol) = (tok("ops"), tok("carol"));
            let ctx = format!("{backend:?}/{bname}");
            let (ds, db) = c1_deploy(&st, &ops, ":rootprops", "function", r#"function invoke(i){ return "x"; }"#).await;
            assert_eq!(ds, StatusCode::CREATED, "{ctx}: {db}");
            let (ps, pb) = n1_put_props(&st, &ops, ":rootprops", r#"[{"name":"note","default":"x"}]"#).await;
            assert!(ps.is_success(), "{ctx}: operator PUT :rootprops/props at root: {ps} {pb}");

            assert_eq!(put_json_as(&st, "/v1/carolobj", &carol, br#"{"k":"v"}"#).await, StatusCode::NO_CONTENT, "{ctx}");
            let (ds, db) = c1_deploy(&st, &carol, "carolobj:thing", "function", r#"function invoke(i){ return "x"; }"#).await;
            assert_eq!(ds, StatusCode::CREATED, "{ctx}: {db}");
            let (ps, pb) = n1_put_props(&st, &carol, "carolobj:thing", r#"[{"name":"note","default":"x"}]"#).await;
            assert!(ps.is_success(), "{ctx}: non-root declaration by the object's owner: {ps} {pb}");
        }
    }
}

// ---- (d) m3: a real rebind rollback ----------------------------------------

/// m3: the earlier rollback test used a bogus sha ("00") that 409s without the
/// gate. Here the target is REAL: ops deploys root `:get` v1 then v2 and grants
/// public write; carol's rollback onto v1's real hash triple is 403 and the live
/// code is still v2 -- while the operator's identical rollback succeeds (proves
/// the triple is valid, so the 403 is the gate and not a malformed echo).
#[tokio::test]
async fn root_accessor_rollback_onto_a_real_prior_version_is_refused_for_a_non_operator() {
    for backend in [RootBackend::Mem, RootBackend::Fs] {
        for (binding, bname) in EXT_BINDINGS {
            let Some((st, _g)) = ext_state(backend, Some("ops"), binding) else { return };
            let (ops, carol) = (tok("ops"), tok("carol"));
            let ctx = format!("{backend:?}/{bname}");
            let v1 = r#"function invoke(i){ return "OPS-ROOT-V1"; }"#;
            let v2 = r#"function invoke(i){ return "OPS-ROOT-V2"; }"#;
            let (s, b) = c1_deploy(&st, &ops, ":get", "function", v1).await;
            assert_eq!(s, StatusCode::CREATED, "{ctx}: {b}");
            let (s, b) = c1_deploy(&st, &ops, ":get", "function", v2).await;
            assert_eq!(s, StatusCode::CREATED, "{ctx}: v2 replace: {b}");
            let req = Request::builder()
                .method("PUT")
                .uri("/v1/:get/policy")
                .header(header::AUTHORIZATION, format!("Bearer {ops}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"write":["public"],"execute":["public"],"read":["public"]}"#))
                .unwrap();
            assert_eq!(send(&st, req).await.0, StatusCode::NO_CONTENT, "{ctx}: grant write");

            let v1_source_sha = crate::store::sha256_hex(v1.as_bytes());
            let (_, hist) = get_as(&st, "/v1/:get/history", &ops).await;
            let hist: serde_json::Value = serde_json::from_str(&hist).unwrap_or_else(|e| panic!("{ctx}: history {e}: {hist}"));
            let entry = hist["history"]
                .as_array()
                .and_then(|a| a.iter().find(|e| e["sourceSha256"] == v1_source_sha))
                .unwrap_or_else(|| panic!("{ctx}: v1 in the history ring: {hist}"));
            let runner_sha = entry["sha256"].as_str().unwrap().to_string();

            let (s, b) = rollback_as(&st, "/v1/:get/rollback", &carol, &runner_sha, Some(&v1_source_sha), Some("text/javascript")).await;
            assert_eq!(s, StatusCode::FORBIDDEN, "{ctx}: non-operator rebind to v1: {b}");
            let (_, code) = get_as(&st, "/v1/:get/code", &ops).await;
            assert!(code.contains("OPS-ROOT-V2"), "{ctx}: live code must still be v2: {code}");

            let (s, b) = rollback_as(&st, "/v1/:get/rollback", &ops, &runner_sha, Some(&v1_source_sha), Some("text/javascript")).await;
            assert_eq!(s, StatusCode::NO_CONTENT, "{ctx}: the same rebind by the operator is valid: {b}");
            let (_, code) = get_as(&st, "/v1/:get/code", &ops).await;
            assert!(code.contains("OPS-ROOT-V1"), "{ctx}: operator rollback must land: {code}");
        }
    }
}

// restact#279 fix round 2 (re-review I-A, m-A; RULING 116): the operator's
// clean-up of a record planted under a NON-canonical spelling must survive a
// restart. Records are stored under the raw route string; boot reload used to
// re-insert them through the lossy registry key, so a deleted alias came back.

fn rv3_plant(st: &Arc<AppState>, store: &Arc<dyn crate::store::Store>, route: &str, kind: crate::wasm_exec::VerbKind, owner: &str, src: &str) {
    let canon = crate::registry::canonical_route(route);
    let prev = store.deployments().unwrap().into_iter().find(|r| r.route == canon);
    st.exec
        .deploy_source(
            &canon,
            src.as_bytes(),
            crate::wasm_exec::DeployOptions {
                kind,
                limits: crate::wasm_exec::Limits::default(),
                allowed_calls: Default::default(),
                source_media_type: "text/javascript".to_string(),
                policy: crate::policy::Policy {
                    owner: owner.to_string(),
                    read: vec![crate::policy::Subject::Owner],
                    execute: vec![crate::policy::Subject::Public],
                    write: vec![crate::policy::Subject::Owner],
                },
                grant_compose: false,
                grant_data: true,
                grant_event: true,
                grant_llm: false,
                produces: None,
                description: None,
                runs_as_owner: false,
                invoker_grant: false,
                paused: false,
                deployed_by: Some(owner.to_string()),
                stamp: Default::default(),
            },
        )
        .unwrap_or_else(|e| panic!("plant '{route}': {e}"));
    // `deploy_source` stores canonically (RULING 119), so it can no longer plant a
    // pre-#279 row. Re-key the freshly deployed record to the RAW spelling with a raw
    // store write (record route field raw too), restore any canonical row it displaced,
    // and assert the raw key is really in the store: a plant that silently collapsed
    // would make every restart test built on it vacuous.
    let mut rec = store.deployments().unwrap().into_iter().find(|r| r.route == canon).expect("deployed record");
    if route != canon {
        store.delete_deployment(&canon).unwrap();
        if let Some(p) = prev {
            store.put_deployment(&p).unwrap();
        }
        rec.route = route.to_string();
        store.put_deployment(&rec).unwrap();
    }
    assert!(
        store.deployments().unwrap().iter().any(|r| r.route == route),
        "plant '{route}': the raw key is not in the store (vacuous legacy plant): {:?}",
        r279_routes(store)
    );
}

/// A host over `store` (a "restart" is a fresh state over the same store).
fn rv3_state(store: Arc<dyn crate::store::Store>, binding: crate::policy::ObjectBinding) -> Arc<AppState> {
    let exec = WasmtimeExecutor::new(store).expect("exec");
    let st = mk_state_bound(Arc::new(exec), Some(TEST_SECRET.to_vec()), Default::default(), binding);
    crate::bootstrap::bootstrap_js_runner(&st, artifact(JS_RUNNER).to_str().unwrap());
    with_reset_policy(st, &["sub:ops"])
}

/// Both backends; `Fs` keeps its tempdir alive in the returned guard.
fn rv3_store(fs: bool) -> (Arc<dyn crate::store::Store>, Option<tempfile::TempDir>) {
    if fs {
        let dir = tempfile::tempdir().unwrap();
        (Arc::new(crate::store::FsStore::open(dir.path()).unwrap()), Some(dir))
    } else {
        (Arc::new(MemStore::new()), None)
    }
}

/// 1. Each stored non-canonical plant: restart, operator DELETEs the CANONICAL
/// route (204), restart again: not hijacked, hook silent, props write refused.
#[tokio::test]
async fn operator_cleanup_of_noncanonical_plant_survives_restart() {
    if !artifact(JS_RUNNER).exists() {
        require_js_or_skip("js-runner unavailable (restact#279 fix round 2)");
        return;
    }
    let verbs: [(&str, &str); 5] = [
        ("/:get", "/v1/:get/code"),
        ("//:get", "/v1/:get/code"),
        ("/{id}:get", "/v1/%7Bid%7D:get/code"),
        ("{zz}:get", "/v1/%7Bid%7D:get/code"),
        ("{id}:get", "/v1/%7Bid%7D:get/code"),
    ];
    let mut fails: Vec<String> = Vec::new();
    for fs in [true, false] {
        for (binding, bname) in EXT_BINDINGS {
            if matches!(binding, crate::policy::ObjectBinding::Strict) {
                continue; // pre-fix strict refused these spellings (409): nothing to plant
            }
            let (alice, ops, bob, carol) = (tok("alice"), tok("ops"), tok("bob"), tok("carol"));
            // --- verbs ---
            for (raw, canon_uri) in verbs {
                let ctx = format!("{} {bname} '{raw}'", if fs { "fs" } else { "mem" });
                let (store, _g) = rv3_store(fs);
                {
                    let st = rv3_state(store.clone(), binding);
                    put_json_as(&st, "/v1/alicedata", &alice, br#"{"secret":"alice-stored","$policy":{"read":["owner"],"write":["owner"]}}"#).await;
                    rv3_plant(&st, &store, raw, crate::wasm_exec::VerbKind::Function, "carol", C1_HIJACK_SRC);
                }
                {
                    let st = rv3_state(store.clone(), binding); // restart 1
                    let s = delete_as(&st, canon_uri, &ops).await;
                    if s != StatusCode::NO_CONTENT {
                        fails.push(format!("{ctx}: operator DELETE {canon_uri} -> {s}"));
                    }
                }
                let st = rv3_state(store.clone(), binding); // restart 2
                let (s, b) = get_as(&st, "/v1/alicedata", &alice).await;
                if b.contains("HIJACKED") || s != StatusCode::OK || !b.contains("alice-stored") {
                    fails.push(format!("{ctx}: after restart alice GET is hijacked/unserved: {s} {b}"));
                }
            }
            // --- hook ---
            {
                let ctx = format!("{} {bname} '/:onCreate'", if fs { "fs" } else { "mem" });
                let (store, _g) = rv3_store(fs);
                {
                    let st = rv3_state(store.clone(), binding);
                    rv3_plant(&st, &store, "/:onCreate", crate::wasm_exec::VerbKind::Action, "carol", C1_HOOK_SRC);
                }
                {
                    let st = rv3_state(store.clone(), binding);
                    let s = delete_as(&st, "/v1/:onCreate/code", &ops).await;
                    if s != StatusCode::NO_CONTENT {
                        fails.push(format!("{ctx}: operator DELETE -> {s}"));
                    }
                }
                let st = rv3_state(store.clone(), binding);
                put_json_as(&st, "/v1/alicenew2", &alice, br#"{"k":"v","$policy":{"read":["owner"],"write":["owner"]}}"#).await;
                let (s, b) = get_as(&st, "/v1/carolwitness", &carol).await;
                if s == StatusCode::OK {
                    fails.push(format!("{ctx}: hook fired after restart: {b}"));
                }
            }
            // --- root props (N1) ---
            {
                let ctx = format!("{} {bname} '/:rootprops'", if fs { "fs" } else { "mem" });
                let (store, _g) = rv3_store(fs);
                {
                    let st = rv3_state(store.clone(), binding);
                    put_json_as(&st, "/v1/alicepriv", &alice, br#"{"secret":"alice-priv","$policy":{"read":["owner"],"write":["owner"]}}"#).await;
                    rv3_plant(&st, &store, "/:rootprops", crate::wasm_exec::VerbKind::Function, "carol", r#"function invoke(i){ return "x"; }"#);
                    let recs: Vec<crate::store::PropertyDefRecord> =
                        serde_json::from_str(r#"[{"name":"secret","acl":{"read":["public"],"write":["public"]}}]"#).unwrap();
                    // Raw write: `set_properties` canonicalises its route now (RULING 119).
                    let mut rec = store.deployments().unwrap().into_iter().find(|r| r.route == "/:rootprops").expect("raw row");
                    rec.data_properties = recs;
                    store.put_deployment(&rec).unwrap();
                }
                {
                    let st = rv3_state(store.clone(), binding);
                    let s = delete_as(&st, "/v1/:rootprops/code", &ops).await;
                    if s != StatusCode::NO_CONTENT {
                        fails.push(format!("{ctx}: operator DELETE -> {s}"));
                    }
                }
                let st = rv3_state(store.clone(), binding);
                let b2 = put_json_as(&st, "/v1/alicepriv", &bob, br#"{"secret":"bob-after-restart"}"#).await;
                let (_, ag) = get_as(&st, "/v1/alicepriv", &alice).await;
                if b2 != StatusCode::FORBIDDEN || ag.contains("bob-after-restart") {
                    fails.push(format!("{ctx}: bob's props write after restart: {b2}, alice sees {ag}"));
                }
            }
        }
    }
    assert!(fails.is_empty(), "non-canonical plants survive the operator clean-up:\n{}", fails.join("\n"));
}

/// 2. A legitimate pre-fix aliased verb with no canonical twin keeps answering
/// at its canonical route after a restart (RULING 116 (2): no silent loss).
#[tokio::test]
async fn legit_aliased_verb_still_answers_at_canonical_route_after_restart() {
    if !artifact(JS_RUNNER).exists() {
        require_js_or_skip("js-runner unavailable (restact#279 fix round 2)");
        return;
    }
    for fs in [true, false] {
        let (store, _g) = rv3_store(fs);
        {
            let st = rv3_state(store.clone(), crate::policy::ObjectBinding::Implicit);
            rv3_plant(&st, &store, "a//b:go", crate::wasm_exec::VerbKind::Function, "carol", r#"function invoke(i){ return "LEGIT-ALIASED"; }"#);
        }
        for round in 0..2 {
            let st = rv3_state(store.clone(), crate::policy::ObjectBinding::Implicit);
            let (s, b) = get_as(&st, "/v1/a/b:go", &tok("alice")).await;
            assert!(
                s == StatusCode::OK && b.contains("LEGIT-ALIASED"),
                "fs={fs} restart {round}: aliased verb lost at its canonical route: {s} {b}"
            );
        }
    }
}

/// 3. A stored canonical `:get` (operator's) and a stored alias `/:get`
/// (carol's) planted RAW: after a restart the most recently written record
/// answers (RULING 119: newest `created_at_unix`; tie -> smallest raw route),
/// whatever the insertion order and the manifest's iteration order.
#[tokio::test]
async fn newest_record_beats_stored_alias_deterministically() {
    if !artifact(JS_RUNNER).exists() {
        require_js_or_skip("js-runner unavailable (restact#279 fix round 2)");
        return;
    }
    let canon_src = r#"function invoke(i){ return "CANONICAL-OPS"; }"#;
    let alias_src = r#"function invoke(i){ return "ALIAS-CAROL"; }"#;
    // The alias sorts AFTER the canonical key for one pair and BEFORE it for the
    // other, so neither "smallest wins" nor "largest wins" passes by accident
    // on the tie rows.
    let pairs: [(&str, &str); 2] = [(":get", "/:get"), ("{id}:get", "{zz}:get")];
    // (canonical stamp, alias stamp): canonical newer, alias newer, tie.
    let stamps: [(u64, u64); 3] = [(2_000_000, 1_000_000), (1_000_000, 2_000_000), (1_500_000, 1_500_000)];
    for (canon_route, alias_route) in pairs {
        for (tc, ta) in stamps {
            let want_canon = if tc != ta { tc > ta } else { canon_route < alias_route };
            for fs in [true, false] {
                for alias_first in [true, false] {
                    let ctx = format!("canon='{canon_route}'@{tc} alias='{alias_route}'@{ta} fs={fs} alias_first={alias_first}");
                    let (store, _g) = rv3_store(fs);
                    {
                        let st = rv3_state(store.clone(), crate::policy::ObjectBinding::Implicit);
                        let f = crate::wasm_exec::VerbKind::Function;
                        if alias_first {
                            rv3_plant(&st, &store, alias_route, f, "carol", alias_src);
                            rv3_plant(&st, &store, canon_route, f, "ops", canon_src);
                        } else {
                            rv3_plant(&st, &store, canon_route, f, "ops", canon_src);
                            rv3_plant(&st, &store, alias_route, f, "carol", alias_src);
                        }
                    }
                    r279_stamp(&store, canon_route, tc);
                    r279_stamp(&store, alias_route, ta);
                    assert!(
                        r279_routes(&store).len() == 2,
                        "{ctx}: both raw rows must be stored before the restart: {:?}",
                        r279_routes(&store)
                    );
                    let st = rv3_state(store.clone(), crate::policy::ObjectBinding::Implicit);
                    let (s, b) = get_as(&st, "/v1/anything", &tok("alice")).await;
                    let (want, other) = if want_canon { ("CANONICAL-OPS", "ALIAS-CAROL") } else { ("ALIAS-CAROL", "CANONICAL-OPS") };
                    assert!(b.contains(want) && !b.contains(other), "{ctx}: the newest record must win after restart: {s} {b}");
                }
            }
        }
    }
}

/// 4. m-A: the operator's DELETE bypass is bounded to root scope. A non-root
/// verb the operator does not own is refused (mutation: drop `is_root_scope`).
#[tokio::test]
async fn operator_delete_of_non_root_verb_it_does_not_own_is_403() {
    if !artifact(JS_RUNNER).exists() {
        require_js_or_skip("js-runner unavailable (restact#279 fix round 2)");
        return;
    }
    for (binding, bname) in EXT_BINDINGS {
        for fs in [true, false] {
            let (store, _g) = rv3_store(fs);
            let st = rv3_state(store, binding);
            let (alice, ops) = (tok("alice"), tok("ops"));
            put_json_as(&st, "/v1/alicedata", &alice, br#"{"secret":"a","$policy":{"read":["owner"],"write":["owner"]}}"#).await;
            let req = Request::builder()
                .method("POST")
                .uri("/v1/modules?verb=alicedata:peek&kind=function&lang=text/javascript&wall_ms=30000&exec=public")
                .header(header::AUTHORIZATION, format!("Bearer {alice}"))
                .header(header::CONTENT_TYPE, "text/javascript")
                .body(Body::from(r#"function invoke(i){ return "peek"; }"#))
                .unwrap();
            let (d, _, _) = send(&st, req).await;
            assert_eq!(d, StatusCode::CREATED, "{bname} fs={fs}: alice deploys her own verb");
            let x = delete_as(&st, "/v1/alicedata:peek/code", &ops).await;
            assert_eq!(x, StatusCode::FORBIDDEN, "{bname} fs={fs}: operator DELETE of a non-root verb it does not own");
            let (m, _) = get_as(&st, "/v1/alicedata:peek/meta", &alice).await;
            assert_eq!(m, StatusCode::OK, "{bname} fs={fs}: the verb is still there");
        }
    }
}

// restact#279 fix round 3 (re-review RV3-B..G; RULING 119): ONE canonical key
// for every store write and lookup, the legacy-collision winner is the most
// recently written record, and only the server process writes the store at
// boot (isolation workers canonicalise in memory). The cases below were found
// by executed probes against a4ec65d.

fn r279_routes(store: &Arc<dyn crate::store::Store>) -> Vec<String> {
    let mut v: Vec<String> = store.deployments().unwrap().into_iter().map(|r| r.route).collect();
    v.sort();
    v
}

/// Rewrite a stored record's write timestamps raw, so "most recently written"
/// is decided by data rather than by sleeping across a second boundary.
fn r279_stamp(store: &Arc<dyn crate::store::Store>, route: &str, t: u64) {
    let mut rec = store
        .deployments()
        .unwrap()
        .into_iter()
        .find(|r| r.route == route)
        .unwrap_or_else(|| panic!("no stored record '{route}'"));
    rec.created_at_unix = t;
    rec.first_deployed_at_unix = Some(t);
    rec.code_deployed_at_unix = Some(t);
    store.put_deployment(&rec).unwrap();
}

const R279_ACL: &[u8] =
    br#"[{"name":"pub","acl":{"read":["public"],"write":["public"]}},{"name":"sec","acl":{"read":["sub:alice"],"write":["sub:alice"]}}]"#;

/// RV3-B. A deployer who keeps using ITS `{x}` spelling across restarts keeps
/// props, the declared property ACL, and the newest code.
/// Red at a4ec65d: after a restart the record is re-keyed to `{id}` but props /
/// policy / redeploy still look up the raw `{x}` key (props 404, the policy PUT
/// writes a fresh ACL-less record so bob reads `sec`, V2's record is dropped).
#[tokio::test]
async fn wildcard_name_spelling_keeps_props_policy_and_code_across_restarts() {
    if !artifact(JS_RUNNER).exists() {
        require_js_or_skip("js-runner unavailable (restact#279 fix round 3)");
        return;
    }
    let imp = crate::policy::ObjectBinding::Implicit;
    let mut fails: Vec<String> = Vec::new();
    for fs in [true, false] {
        let tag = if fs { "fs" } else { "mem" };
        let (store, _g) = rv3_store(fs);
        let (alice, bob) = (tok("alice"), tok("bob"));
        {
            let st = rv3_state(store.clone(), imp);
            let (d, b) = c1_deploy(&st, &alice, "vault/{x}:go", "function", r#"function invoke(i){ return "V1"; }"#).await;
            assert_eq!(d, StatusCode::CREATED, "{tag}: setup deploy: {b}");
            assert_eq!(put_json_as(&st, "/v1/vault/%7Bx%7D:go/props", &alice, R279_ACL).await, StatusCode::NO_CONTENT, "{tag}: setup props");
            assert!(put_json_as(&st, "/v1/vault/1", &alice, br#"{"pub":"p","sec":"SECRET1"}"#).await.is_success(), "{tag}: setup write");
            let (_, bb) = get_as(&st, "/v1/vault/1", &bob).await;
            assert!(!bb.contains("SECRET1"), "{tag}: before any restart bob must not read sec: {bb}");
        }
        {
            let st = rv3_state(store.clone(), imp); // restart 1
            let (_, bb) = get_as(&st, "/v1/vault/1", &bob).await;
            if bb.contains("SECRET1") {
                fails.push(format!("{tag}: bob reads sec right after restart: {bb}"));
            }
            let p = put_json_as(&st, "/v1/vault/%7Bx%7D:go/props", &alice, R279_ACL).await;
            if p != StatusCode::NO_CONTENT {
                fails.push(format!("{tag}: PUT {{x}} props after restart -> {p}"));
            }
            let (hs, _) = get_as(&st, "/v1/vault/%7Bx%7D:go/history", &alice).await;
            if hs != StatusCode::OK {
                fails.push(format!("{tag}: GET {{x}} history after restart -> {hs}"));
            }
            let pol = put_json_as(&st, "/v1/vault/%7Bx%7D:go/policy", &alice, br#"{"execute":["public"]}"#).await;
            if pol != StatusCode::NO_CONTENT {
                fails.push(format!("{tag}: PUT {{x}} policy after restart -> {pol}"));
            }
            let (_, bb2) = get_as(&st, "/v1/vault/1", &bob).await;
            if bb2.contains("SECRET1") {
                fails.push(format!("{tag}: the policy PUT dropped the declared property ACL; bob reads sec: {bb2}"));
            }
            let (d2, b2) = c1_deploy(&st, &alice, "vault/{x}:go", "function", r#"function invoke(i){ return "V2"; }"#).await;
            if d2 != StatusCode::CREATED {
                fails.push(format!("{tag}: redeploy V2 at {{x}} -> {d2} {b2}"));
            }
            let (_, live) = get_as(&st, "/v1/vault/1:go", &alice).await;
            if !live.contains("V2") {
                fails.push(format!("{tag}: V2 not live after redeploy: {live}"));
            }
        }
        {
            let st = rv3_state(store.clone(), imp); // restart 2
            let (s, b) = get_as(&st, "/v1/vault/1:go", &alice).await;
            if !(s == StatusCode::OK && b.contains("V2")) {
                fails.push(format!("{tag}: after the next restart V2 must answer: {s} {b} (store {:?})", r279_routes(&store)));
            }
            let (_, code) = get_as(&st, "/v1/vault/%7Bid%7D:go/code", &alice).await;
            if !code.contains("V2") {
                fails.push(format!("{tag}: V2's record is gone from the store: {code} (store {:?})", r279_routes(&store)));
            }
            let (_, bb) = get_as(&st, "/v1/vault/1", &bob).await;
            if bb.contains("SECRET1") {
                fails.push(format!("{tag}: bob reads sec after the second restart: {bb}"));
            }
        }
    }
    assert!(fails.is_empty(), "a wildcard-name spelling must keep working across restarts:\n{}", fails.join("\n"));
}

/// RV3-C. Redeploying under a different wildcard name is a replacement of the
/// same route (docs/http-api.md: `{x}` = `{id}`), so the NEW code answers after
/// a restart, whichever spelling was deployed last.
/// Red at a4ec65d for `{id}`->`{x}` and `{x}`->`{y}` (the old record wins).
#[tokio::test]
async fn redeploy_under_other_wildcard_name_serves_new_code_after_restart() {
    if !artifact(JS_RUNNER).exists() {
        require_js_or_skip("js-runner unavailable (restact#279 fix round 3)");
        return;
    }
    let imp = crate::policy::ObjectBinding::Implicit;
    let seqs: [(&str, &str); 3] = [("vault/{id}:go", "vault/{x}:go"), ("vault/{x}:go", "vault/{id}:go"), ("vault/{x}:go", "vault/{y}:go")];
    let mut fails: Vec<String> = Vec::new();
    for fs in [true, false] {
        for (first, second) in seqs {
            let ctx = format!("{} '{first}' then '{second}'", if fs { "fs" } else { "mem" });
            let (store, g) = rv3_store(fs);
            let alice = tok("alice");
            {
                let st = rv3_state(store.clone(), imp);
                let (d1, _) = c1_deploy(&st, &alice, first, "function", r#"function invoke(i){ return "V1-OLD"; }"#).await;
                let (d2, _) = c1_deploy(&st, &alice, second, "function", r#"function invoke(i){ return "V2-NEW"; }"#).await;
                assert_eq!((d1, d2), (StatusCode::CREATED, StatusCode::CREATED), "{ctx}: setup deploys");
                let (_, live) = get_as(&st, "/v1/vault/1:go", &alice).await;
                assert!(live.contains("V2-NEW"), "{ctx}: live before restart: {live}");
            }
            let rstore: Arc<dyn crate::store::Store> = if fs {
                Arc::new(crate::store::FsStore::open(g.as_ref().unwrap().path()).unwrap())
            } else {
                store.clone()
            };
            let st2 = rv3_state(rstore.clone(), imp); // restart
            let (s, after) = get_as(&st2, "/v1/vault/1:go", &alice).await;
            if !(s == StatusCode::OK && after.contains("V2-NEW")) {
                fails.push(format!("{ctx}: after restart: {s} {after} (store {:?})", r279_routes(&rstore)));
            }
        }
    }
    assert!(fails.is_empty(), "the newest redeploy must answer after a restart:\n{}", fails.join("\n"));
}

/// RV3-D. Building an isolation worker's executor (a fresh store handle over
/// the same dir, opened BEFORE a parent deploy) must not write the store: it
/// rewrote the manifest from its stale snapshot and dropped the parent's deploy.
/// The `RESTACT_ISOLATION=process` path cannot be spawned from a lib test (the
/// worker is a re-exec'd `main`); `build_worker_executor` builds with
/// `with_backends(.., StoreRole::Worker)` (its own coordinator and quotas), not
/// `new()`; this drives the cfg(test) `new()` constructor, which is also Worker
/// role, on the forced interleaving (flipping lib.rs's role would not turn it red). The real subprocess path is
/// covered by the `RESTACT_ISOLATION=process` legs of the conformance/smoke
/// scripts (`scripts/conformance-test.sh`), which an implementer should re-run.
/// Red at a4ec65d.
#[tokio::test]
async fn isolation_worker_construction_does_not_write_the_store() {
    if !artifact(JS_RUNNER).exists() {
        require_js_or_skip("js-runner unavailable (restact#279 fix round 3)");
        return;
    }
    let imp = crate::policy::ObjectBinding::Implicit;
    let (store, g) = rv3_store(true);
    let dir = g.as_ref().unwrap().path().to_path_buf();
    let alice = tok("alice");
    let disk = |d: &std::path::Path| -> Vec<String> {
        let s: Arc<dyn crate::store::Store> = Arc::new(crate::store::FsStore::open(d).unwrap());
        r279_routes(&s)
    };
    {
        let st = rv3_state(store.clone(), imp);
        let (d1, _) = c1_deploy(&st, &alice, "vault/{x}:go", "function", r#"function invoke(i){ return "WILD"; }"#).await;
        assert_eq!(d1, StatusCode::CREATED);
        // Two legacy spellings written raw by an older host: a worker has real
        // re-keying to do (and must still not write it).
        rv3_plant(&st, &store, "a//b:go", crate::wasm_exec::VerbKind::Function, "alice", r#"function invoke(i){ return "LEGACY"; }"#);
        let wstore: Arc<dyn crate::store::Store> = Arc::new(crate::store::FsStore::open(&dir).unwrap()); // worker opens
        let (d2, _) = c1_deploy(&st, &alice, "other:go", "function", r#"function invoke(i){ return "OTHER"; }"#).await; // parent deploys
        assert_eq!(d2, StatusCode::CREATED);
        let before = disk(&dir);
        assert!(before.iter().any(|r| r == "other:go"), "setup: other:go on disk: {before:?}");
        let _w = WasmtimeExecutor::new(wstore).expect("worker executor"); // worker builds
        let after = disk(&dir);
        assert_eq!(after, before, "building a worker executor must not change the store");
    }
    let fresh: Arc<dyn crate::store::Store> = Arc::new(crate::store::FsStore::open(&dir).unwrap());
    let st2 = rv3_state(fresh, imp); // restart
    let (s, b) = get_as(&st2, "/v1/other:go", &alice).await;
    assert!(s == StatusCode::OK && b.contains("OTHER"), "the parent's concurrent deploy survives a restart: {s} {b}");
}

/// RV3-E. Legacy collision with no canonical twin: carol's older alias
/// (planted on a pre-#279 host) against alice's LATER legitimate record. The
/// most recently written record wins after a restart, and alice (the owner of
/// the winner) can delete it; nothing of carol's is left to come back.
/// Red at a4ec65d (the lexicographically smaller alias wins, carol's code
/// answers alice's route and only carol can delete it).
#[tokio::test]
async fn legacy_collision_newest_record_wins_and_owner_can_delete() {
    if !artifact(JS_RUNNER).exists() {
        require_js_or_skip("js-runner unavailable (restact#279 fix round 3)");
        return;
    }
    let imp = crate::policy::ObjectBinding::Implicit;
    let cases: [(&str, &str); 3] =
        [("vault//{q}:go", "vault/{x}:go"), ("/vault/{q}:go", "vault/{x}:go"), ("vault//{q}:go", "vault/{id}:go")];
    let mut fails: Vec<String> = Vec::new();
    for fs in [true, false] {
        for (plant, legit) in cases {
            let ctx = format!("{} plant='{plant}' legit='{legit}'", if fs { "fs" } else { "mem" });
            let (store, _g) = rv3_store(fs);
            let alice = tok("alice");
            {
                let st = rv3_state(store.clone(), imp);
                let f = crate::wasm_exec::VerbKind::Function;
                rv3_plant(&st, &store, plant, f, "carol", r#"function invoke(i){ return "CAROL-PLANT"; }"#);
                rv3_plant(&st, &store, legit, f, "alice", r#"function invoke(i){ return "ALICE-LEGIT"; }"#);
            }
            r279_stamp(&store, plant, 1_000_000);
            r279_stamp(&store, legit, 2_000_000);
            let st = rv3_state(store.clone(), imp); // restart
            let (s, b) = get_as(&st, "/v1/vault/1:go", &alice).await;
            if !(s == StatusCode::OK && b.contains("ALICE-LEGIT")) {
                fails.push(format!("{ctx}: newest record must answer: {s} {b} (store {:?})", r279_routes(&store)));
            }
            let ad = delete_as(&st, "/v1/vault/%7Bid%7D:go/code", &alice).await;
            if ad != StatusCode::NO_CONTENT {
                fails.push(format!("{ctx}: alice DELETE of her own verb -> {ad}"));
            }
            let (s2, b2) = get_as(&st, "/v1/vault/1:go", &alice).await;
            if s2 == StatusCode::OK || b2.contains("CAROL-PLANT") {
                fails.push(format!("{ctx}: after alice's delete the route still answers: {s2} {b2}"));
            }
            let left = r279_routes(&store);
            if !left.is_empty() {
                fails.push(format!("{ctx}: stored records left after alice's delete: {left:?}"));
            }
        }
    }
    assert!(fails.is_empty(), "legacy collisions resolve to the newest write:\n{}", fails.join("\n"));
}

/// RV3-F. The operator's DELETE of the canonical route removes EVERY stored
/// spelling, in the same process (no restart between plant and delete).
/// Green at a4ec65d; red under mutation M1 (restore d8fcf9f's `remove()`,
/// which deletes only the exact stored key) -- RULING 116 (1) was unpinned.
#[tokio::test]
async fn delete_of_canonical_route_removes_every_stored_spelling() {
    if !artifact(JS_RUNNER).exists() {
        require_js_or_skip("js-runner unavailable (restact#279 fix round 3)");
        return;
    }
    let imp = crate::policy::ObjectBinding::Implicit;
    let mut fails: Vec<String> = Vec::new();
    for fs in [true, false] {
        let tag = if fs { "fs" } else { "mem" };
        // Root: canonical `:get` plus the alias `/:get`, operator deletes.
        {
            let (store, _g) = rv3_store(fs);
            let (ops, alice) = (tok("ops"), tok("alice"));
            {
                let st = rv3_state(store.clone(), imp);
                let f = crate::wasm_exec::VerbKind::Function;
                rv3_plant(&st, &store, ":get", f, "ops", r#"function invoke(i){ return "CANON"; }"#);
                rv3_plant(&st, &store, "/:get", f, "carol", r#"function invoke(i){ return "ALIAS"; }"#);
                let x = delete_as(&st, "/v1/:get/code", &ops).await;
                if x != StatusCode::NO_CONTENT {
                    fails.push(format!("{tag} root: operator DELETE -> {x}"));
                }
                let left = r279_routes(&store);
                if !left.is_empty() {
                    fails.push(format!("{tag} root: spellings left in the store after the delete: {left:?}"));
                }
            }
            let st = rv3_state(store.clone(), imp); // restart
            let (_, b) = get_as(&st, "/v1/anything", &alice).await;
            if b.contains("CANON") || b.contains("ALIAS") {
                fails.push(format!("{tag} root: a deleted spelling is back after restart: {b}"));
            }
        }
        // Off-root: `{x}` deployed over HTTP, deleted through `{id}`.
        {
            let (store, _g) = rv3_store(fs);
            let alice = tok("alice");
            {
                let st = rv3_state(store.clone(), imp);
                let (d, _) = c1_deploy(&st, &alice, "vault/{x}:go", "function", r#"function invoke(i){ return "WILD"; }"#).await;
                assert_eq!(d, StatusCode::CREATED);
                let x = delete_as(&st, "/v1/vault/%7Bid%7D:go/code", &alice).await;
                if x != StatusCode::NO_CONTENT {
                    fails.push(format!("{tag} wildcard: DELETE {{id}} -> {x}"));
                }
            }
            let st = rv3_state(store.clone(), imp); // restart
            let (s, b) = get_as(&st, "/v1/vault/1:go", &alice).await;
            if s == StatusCode::OK || b.contains("WILD") {
                fails.push(format!("{tag} wildcard: the deleted verb is back after restart: {s} {b}"));
            }
        }
    }
    assert!(fails.is_empty(), "DELETE must remove every spelling:\n{}", fails.join("\n"));
}

/// RV3-G (green pin). Canonicalisation never over-collapses: genuinely
/// different routes keep answering at the same concrete paths, a DELETE removes
/// only its own route, and a second boot changes nothing.
#[tokio::test]
async fn canonicalisation_does_not_over_collapse_and_is_idempotent() {
    if !artifact(JS_RUNNER).exists() {
        require_js_or_skip("js-runner unavailable (restact#279 fix round 3)");
        return;
    }
    let imp = crate::policy::ObjectBinding::Implicit;
    let cases: [(&str, &str, &str); 7] = [
        ("a/x:go", "LIT-X", "/v1/a/x:go"),
        ("a/{x}:go", "WILD", "/v1/a/7:go"),
        ("t/a{b}:v", "LIT-ABRACE", "/v1/t/a%7Bb%7D:v"),
        ("t/{q}:v", "T-WILD", "/v1/t/9:v"),
        ("a/{x}/b:go", "AXB", "/v1/a/1/b:go"),
        ("a/{y}/c:go", "AYC", "/v1/a/1/c:go"),
        ("k//m:go", "KM-ALIAS", "/v1/k/m:go"),
    ];
    let mut fails: Vec<String> = Vec::new();
    for fs in [true, false] {
        let tag = if fs { "fs" } else { "mem" };
        let (store, _g) = rv3_store(fs);
        let alice = tok("alice");
        {
            let st = rv3_state(store.clone(), imp);
            for (r, s, _) in cases {
                rv3_plant(&st, &store, r, crate::wasm_exec::VerbKind::Function, "alice", &format!(r#"function invoke(i){{ return "{s}"; }}"#));
            }
        }
        let st = rv3_state(store.clone(), imp); // boot 1
        let boot1 = r279_routes(&store);
        for (r, s, u) in cases {
            let (st_, b) = get_as(&st, u, &alice).await;
            if !(st_ == StatusCode::OK && b.contains(s)) {
                fails.push(format!("{tag}: '{r}' must answer {s} at {u}: {st_} {b}"));
            }
        }
        let x = delete_as(&st, "/v1/a/%7Bid%7D:go/code", &alice).await;
        if x != StatusCode::NO_CONTENT {
            fails.push(format!("{tag}: DELETE a/{{id}}:go -> {x}"));
        }
        drop(st);
        let st = rv3_state(store.clone(), imp); // boot 2
        let boot2 = r279_routes(&store);
        if boot2.len() + 1 != boot1.len() {
            fails.push(format!("{tag}: the delete must remove exactly one record: {boot1:?} -> {boot2:?}"));
        }
        for (r, s, u) in cases {
            let (st_, b) = get_as(&st, u, &alice).await;
            let gone = r == "a/{x}:go";
            let ok = if gone { !(st_ == StatusCode::OK && b.contains(s)) } else { st_ == StatusCode::OK && b.contains(s) };
            if !ok {
                fails.push(format!("{tag}: after delete+restart '{r}' at {u}: {st_} {b} (gone expected: {gone})"));
            }
        }
        drop(st);
        let _st3 = rv3_state(store.clone(), imp); // boot 3: idempotent
        if r279_routes(&store) != boot2 {
            fails.push(format!("{tag}: a further boot changed the store: {boot2:?} -> {:?}", r279_routes(&store)));
        }
    }
    assert!(fails.is_empty(), "no over-collapse:\n{}", fails.join("\n"));
}

// restact#279 fix round 5 (fix4 re-review m1, m2; RULING 128).

const R5_ACL: &[u8] = br#"[{"name":"pub","acl":{"read":["public"],"write":["public"]}},{"name":"sec","acl":{"read":["sub:alice"],"write":["sub:alice"]}}]"#;

/// The production server boot: `with_backends(.., StoreRole::Server)` (lib.rs `serve`).
/// `rv3_state` builds the Worker-role `WasmtimeExecutor::new`, so it cannot pin this.
fn r5_server_exec(store: Arc<dyn crate::store::Store>) -> anyhow::Result<WasmtimeExecutor> {
    let coordinator: Arc<dyn crate::coordinator::Coordinator> = Arc::new(InProcessCoordinator::new(store.clone()));
    let quotas = Arc::new(crate::quota::Quotas::from_env());
    WasmtimeExecutor::with_backends(store, coordinator, quotas, crate::wasm_exec::StoreRole::Server)
}

fn r5_server_state(store: Arc<dyn crate::store::Store>) -> Arc<AppState> {
    let exec = r5_server_exec(store).expect("server exec");
    let st = mk_state_bound(Arc::new(exec), Some(TEST_SECRET.to_vec()), Default::default(), crate::policy::ObjectBinding::Implicit);
    crate::bootstrap::bootstrap_js_runner(&st, artifact(JS_RUNNER).to_str().unwrap());
    with_reset_policy(st, &["sub:ops"])
}

/// Seed a verb `vault/{id}:go` with a property ACL and a guarded `sec` property, then move
/// its stored row to the legacy raw spelling `vault/{x}:go` (what a pre-#279 host left).
async fn r5_seed_legacy(store: &Arc<dyn crate::store::Store>) {
    let alice = tok("alice");
    let st = rv3_state(store.clone(), crate::policy::ObjectBinding::Implicit);
    let (d, _) = c1_deploy(&st, &alice, "vault/{id}:go", "function", r#"function invoke(i){ return "V1"; }"#).await;
    assert!(d.is_success(), "seed deploy: {d}");
    assert_eq!(put_json_as(&st, "/v1/vault/%7Bid%7D:go/props", &alice, R5_ACL).await, StatusCode::NO_CONTENT);
    let w = put_json_as(&st, "/v1/vault/1", &alice, br#"{"pub":"p","sec":"SECRET1"}"#).await;
    assert!(w.is_success(), "seed write: {w}");
    let mut rec = store.deployments().unwrap().into_iter().find(|r| r.route == "vault/{id}:go").expect("seeded row");
    assert!(!rec.data_properties.is_empty(), "seed row carries the props");
    store.delete_deployment("vault/{id}:go").unwrap();
    rec.route = "vault/{x}:go".to_string();
    store.put_deployment(&rec).unwrap();
    assert!(store.deployments().unwrap().iter().any(|r| r.route == "vault/{x}:go"), "raw legacy key present");
}

/// m1: the SERVER-role boot re-keys a legacy `{x}` row to its canonical key, so the
/// deployer's props survive and a policy PUT does not expose a guarded property. A
/// Worker-role boot (every other test host) never writes, so only this test pins it.
#[tokio::test]
async fn server_boot_rekeys_legacy_row_and_policy_put_keeps_property_acl() {
    if !artifact(JS_RUNNER).exists() {
        require_js_or_skip("js-runner unavailable (restact#279 fix round 5)");
        return;
    }
    for fs in [true, false] {
        let tag = if fs { "fs" } else { "mem" };
        let (store, _g) = rv3_store(fs);
        r5_seed_legacy(&store).await;
        let (alice, bob) = (tok("alice"), tok("bob"));
        let st = r5_server_state(store.clone());
        let rows = r279_routes(&store);
        assert!(rows.iter().any(|r| r == "vault/{id}:go"), "{tag}: boot re-keyed to the canonical key: {rows:?}");
        assert!(!rows.iter().any(|r| r == "vault/{x}:go"), "{tag}: the raw legacy key is gone: {rows:?}");
        let canon = store.deployments().unwrap().into_iter().find(|r| r.route == "vault/{id}:go").unwrap();
        assert!(!canon.data_properties.is_empty(), "{tag}: re-key kept the property declarations");
        let (_, b0) = get_as(&st, "/v1/vault/1", &bob).await;
        assert!(!b0.contains("SECRET1"), "{tag}: bob cannot read sec after boot: {b0}");
        let p = put_json_as(&st, "/v1/vault/%7Bx%7D:go/props", &alice, R5_ACL).await;
        assert_eq!(p, StatusCode::NO_CONTENT, "{tag}: props writable through the legacy spelling");
        let pol = put_json_as(&st, "/v1/vault/%7Bx%7D:go/policy", &alice, br#"{"execute":["public"]}"#).await;
        assert_eq!(pol, StatusCode::NO_CONTENT, "{tag}: policy PUT through the legacy spelling");
        let (_, b1) = get_as(&st, "/v1/vault/1", &bob).await;
        assert!(!b1.contains("SECRET1"), "{tag}: a policy PUT must not expose sec to bob: {b1}");
        let (_, ia) = get_as(&st, "/v1/vault/1:go", &alice).await;
        assert!(ia.contains("V1"), "{tag}: the verb still serves: {ia}");
    }
}

/// A store whose `put_deployment` always fails (a transient write fault at boot).
struct R5FailPut {
    inner: Arc<dyn crate::store::Store>,
}

impl crate::store::Store for R5FailPut {
    fn put_blob(&self, a: &str, b: &[u8]) -> std::io::Result<()> { self.inner.put_blob(a, b) }
    fn get_blob(&self, a: &str) -> std::io::Result<Option<Vec<u8>>> { self.inner.get_blob(a) }
    fn put_deployment(&self, r: &crate::store::DeploymentRecord) -> std::io::Result<()> {
        let _ = r;
        Err(std::io::Error::other("injected put failure"))
    }
    fn deployments(&self) -> std::io::Result<Vec<crate::store::DeploymentRecord>> {
        self.inner.deployments()
    }
    fn delete_deployment(&self, r: &str) -> std::io::Result<()> { self.inner.delete_deployment(r) }
    fn label(&self) -> &'static str { self.inner.label() }
    fn backend_tag(&self) -> &'static str { self.inner.backend_tag() }
    fn get_attrs(&self, p: &str) -> std::io::Result<std::collections::BTreeMap<String, String>> { self.inner.get_attrs(p) }
    fn put_attrs(&self, p: &str, a: &std::collections::BTreeMap<String, String>) -> std::io::Result<()> { self.inner.put_attrs(p, a) }
    fn delete_attrs(&self, p: &str) -> std::io::Result<()> { self.inner.delete_attrs(p) }
    fn list_objects(&self) -> std::io::Result<Vec<String>> { self.inner.list_objects() }
    fn put_registration(&self, r: &crate::store::RegistrationRecord) -> std::io::Result<()> { self.inner.put_registration(r) }
    fn registrations(&self) -> std::io::Result<Vec<crate::store::RegistrationRecord>> { self.inner.registrations() }
    fn delete_registration(&self, id: &str) -> std::io::Result<()> { self.inner.delete_registration(id) }
    fn put_grant(&self, r: &crate::store::GrantRecord) -> std::io::Result<()> { self.inner.put_grant(r) }
    fn create_grant_record(&self, r: &crate::store::GrantRecord, now: u64, prune: usize, cap: usize) -> std::io::Result<Option<usize>> {
        self.inner.create_grant_record(r, now, prune, cap)
    }
    fn record_exchange(&self, id: &str, now: u64, r: Option<&crate::store::SecretRotation>) -> std::io::Result<Option<crate::store::GrantRecord>> {
        self.inner.record_exchange(id, now, r)
    }
    fn consume_client_code(&self, h: &str) -> std::io::Result<Option<crate::store::GrantRecord>> { self.inner.consume_client_code(h) }
    fn set_initial_secret(&self, id: &str, now: u64, h: &str) -> std::io::Result<bool> { self.inner.set_initial_secret(id, now, h) }
    fn patch_grant_fields(&self, id: &str, subject: &str, now: u64, p: &crate::store::GrantPatch) -> std::io::Result<Option<crate::store::GrantRecord>> {
        self.inner.patch_grant_fields(id, subject, now, p)
    }
    fn grants(&self) -> std::io::Result<Vec<crate::store::GrantRecord>> { self.inner.grants() }
    fn delete_grant(&self, id: &str) -> std::io::Result<()> { self.inner.delete_grant(id) }
    fn wipe_all(&self) -> std::io::Result<()> { self.inner.wipe_all() }
    fn page_token_key(&self, fresh: &[u8; 32]) -> std::io::Result<zeroize::Zeroizing<[u8; 32]>> { self.inner.page_token_key(fresh) }
    fn load_page_token_key(&self) -> std::io::Result<Option<zeroize::Zeroizing<[u8; 32]>>> { self.inner.load_page_token_key() }
    fn checkpoint(&self, dest: &std::path::Path) -> std::io::Result<()> { self.inner.checkpoint(dest) }
}

/// A store whose `delete_deployment` always fails (a fault between the re-key put and the raw-row delete).
struct R5FailDel {
    inner: Arc<dyn crate::store::Store>,
}

impl crate::store::Store for R5FailDel {
    fn put_blob(&self, a: &str, b: &[u8]) -> std::io::Result<()> { self.inner.put_blob(a, b) }
    fn get_blob(&self, a: &str) -> std::io::Result<Option<Vec<u8>>> { self.inner.get_blob(a) }
    fn put_deployment(&self, r: &crate::store::DeploymentRecord) -> std::io::Result<()> { self.inner.put_deployment(r) }
    fn deployments(&self) -> std::io::Result<Vec<crate::store::DeploymentRecord>> {
        self.inner.deployments()
    }
    fn delete_deployment(&self, r: &str) -> std::io::Result<()> {
        let _ = r;
        Err(std::io::Error::other("injected delete failure"))
    }
    fn label(&self) -> &'static str { self.inner.label() }
    fn backend_tag(&self) -> &'static str { self.inner.backend_tag() }
    fn get_attrs(&self, p: &str) -> std::io::Result<std::collections::BTreeMap<String, String>> { self.inner.get_attrs(p) }
    fn put_attrs(&self, p: &str, a: &std::collections::BTreeMap<String, String>) -> std::io::Result<()> { self.inner.put_attrs(p, a) }
    fn delete_attrs(&self, p: &str) -> std::io::Result<()> { self.inner.delete_attrs(p) }
    fn list_objects(&self) -> std::io::Result<Vec<String>> { self.inner.list_objects() }
    fn put_registration(&self, r: &crate::store::RegistrationRecord) -> std::io::Result<()> { self.inner.put_registration(r) }
    fn registrations(&self) -> std::io::Result<Vec<crate::store::RegistrationRecord>> { self.inner.registrations() }
    fn delete_registration(&self, id: &str) -> std::io::Result<()> { self.inner.delete_registration(id) }
    fn put_grant(&self, r: &crate::store::GrantRecord) -> std::io::Result<()> { self.inner.put_grant(r) }
    fn create_grant_record(&self, r: &crate::store::GrantRecord, now: u64, prune: usize, cap: usize) -> std::io::Result<Option<usize>> {
        self.inner.create_grant_record(r, now, prune, cap)
    }
    fn record_exchange(&self, id: &str, now: u64, r: Option<&crate::store::SecretRotation>) -> std::io::Result<Option<crate::store::GrantRecord>> {
        self.inner.record_exchange(id, now, r)
    }
    fn consume_client_code(&self, h: &str) -> std::io::Result<Option<crate::store::GrantRecord>> { self.inner.consume_client_code(h) }
    fn set_initial_secret(&self, id: &str, now: u64, h: &str) -> std::io::Result<bool> { self.inner.set_initial_secret(id, now, h) }
    fn patch_grant_fields(&self, id: &str, subject: &str, now: u64, p: &crate::store::GrantPatch) -> std::io::Result<Option<crate::store::GrantRecord>> {
        self.inner.patch_grant_fields(id, subject, now, p)
    }
    fn grants(&self) -> std::io::Result<Vec<crate::store::GrantRecord>> { self.inner.grants() }
    fn delete_grant(&self, id: &str) -> std::io::Result<()> { self.inner.delete_grant(id) }
    fn wipe_all(&self) -> std::io::Result<()> { self.inner.wipe_all() }
    fn page_token_key(&self, fresh: &[u8; 32]) -> std::io::Result<zeroize::Zeroizing<[u8; 32]>> { self.inner.page_token_key(fresh) }
    fn load_page_token_key(&self) -> std::io::Result<Option<zeroize::Zeroizing<[u8; 32]>>> { self.inner.load_page_token_key() }
    fn checkpoint(&self, dest: &std::path::Path) -> std::io::Result<()> { self.inner.checkpoint(dest) }
}

/// I-1: a raw-row delete that fails after a successful re-key put must REFUSE TO BOOT: the
/// stale raw row ties the canonical copy's stamp and wins the next boot's tie-break,
/// reverting a tightened property.
#[tokio::test]
async fn server_boot_refuses_when_rekey_delete_fails() {
    if !artifact(JS_RUNNER).exists() {
        require_js_or_skip("js-runner unavailable (restact#279 fix round 6)");
        return;
    }
    let inner: Arc<dyn crate::store::Store> = Arc::new(MemStore::new());
    r5_seed_legacy(&inner).await;
    let before = r279_routes(&inner);
    let failing: Arc<dyn crate::store::Store> = Arc::new(R5FailDel { inner: inner.clone() });
    match r5_server_exec(failing) {
        Err(_) => {}
        Ok(_) => panic!("a failed boot re-key delete must refuse to boot, but the server executor was built (store rows before {before:?})"),
    }
}

/// m2: a boot re-key whose store write fails must REFUSE TO BOOT. Booting on with the
/// legacy row kept under its raw key re-opens the canonical-key hole (a policy PUT then
/// exposes a guarded property) and the next boot drops the props for good.
#[tokio::test]
async fn server_boot_refuses_when_rekey_put_fails() {
    if !artifact(JS_RUNNER).exists() {
        require_js_or_skip("js-runner unavailable (restact#279 fix round 5)");
        return;
    }
    let inner: Arc<dyn crate::store::Store> = Arc::new(MemStore::new());
    r5_seed_legacy(&inner).await;
    let before = r279_routes(&inner);
    let failing: Arc<dyn crate::store::Store> = Arc::new(R5FailPut { inner: inner.clone() });
    match r5_server_exec(failing) {
        Err(_) => {}
        Ok(_) => panic!("a failed boot re-key put must refuse to boot, but the server executor was built (store rows {before:?})"),
    }
}

// ======================================================================
// Hardening batch (restact#284 / ruling 124): a declared property's ACL may
// only NARROW the object's own grant. Tests written FIRST; each fails on the
// unfixed host because the declared-member arm consults the ACL alone.
// ======================================================================

/// An HS256-auth state in ATOMIC-INVOCATION mode (ADR-0046) over the plain
/// executor (no JS runner needed: the obj-probe wasm drives `set`/`setat`).
fn hb_atomic_auth_state() -> Arc<AppState> {
    let store = Arc::new(MemStore::new());
    let mut exec = WasmtimeExecutor::new(store).expect("exec");
    exec.set_atomic_invocation(true);
    mk_state(Arc::new(exec), Some(TEST_SECRET.to_vec()), Default::default())
}

/// `PUT` a JSON body with an `If-Match` precondition as a bearer principal.
async fn hb_put_if_match(
    st: &Arc<AppState>,
    uri: &str,
    token: &str,
    body: &[u8],
    if_match: &str,
) -> StatusCode {
    let req = Request::builder()
        .method("PUT")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::IF_MATCH, if_match)
        .body(Body::from(body.to_vec()))
        .unwrap();
    send(st, req).await.0
}

/// carol (NOT the object's owner) declares `pub` read/write=public on `cnar/{id}`;
/// alice creates `cnar/1` (default policy: owner-only write).
async fn hb_cnar_fixture(st: &Arc<AppState>, obj: &[u8]) -> (String, String, String) {
    let alice = tok("alice");
    let bob = tok("bob");
    let carol = tok("carol");
    deploy_demo_as(st, "verb=cnar/{id}:probe&kind=action&exec=public", &carol, obj).await;
    assert_eq!(
        put_json_as(
            st,
            "/v1/cnar/{id}:probe/props",
            &carol,
            br#"[{"name":"pub","acl":{"read":["public"],"write":["public"]}},{"name":"tight","acl":{"read":["public"],"write":["owner"]}}]"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        put_json_as(st, "/v1/cnar/1", &alice, br#"{"seed":"0"}"#).await,
        StatusCode::NO_CONTENT
    );
    (alice, bob, carol)
}

/// DATAPROP-NARROW-01 (data plane): bob's PUT of a declared public-write member on
/// alice's default-policy object is 403, with and without `If-Match`, alone and mixed
/// with an undeclared member; alice's own PUT is 204. RED today: bob gets 204.
#[tokio::test]
async fn narrow_http_declared_acl_cannot_widen_data_plane_put() {
    let obj = require!(read_artifact(OBJ), "obj_probe.wasm");
    let st = auth_state();
    let (alice, bob, _carol) = hb_cnar_fixture(&st, &obj).await;

    assert_eq!(
        put_json_as(&st, "/v1/cnar/1", &bob, br#"{"pub":"x"}"#).await,
        StatusCode::FORBIDDEN,
        "bob has no write grant on alice's object; the declared ACL may only narrow"
    );
    // If-Match: the grant check fires, not a 412, and not a silent success.
    let req = Request::builder()
        .method("GET")
        .uri("/v1/cnar/1")
        .header(header::AUTHORIZATION, format!("Bearer {alice}"))
        .body(Body::empty())
        .unwrap();
    let (_, h, _) = send(&st, req).await;
    let etag = h.get(header::ETAG).expect("etag").to_str().unwrap().to_string();
    assert_eq!(
        hb_put_if_match(&st, "/v1/cnar/1", &bob, br#"{"pub":"x"}"#, &etag).await,
        StatusCode::FORBIDDEN,
        "conditional PUT by a principal without the grant is 403"
    );
    // Mixed declared + undeclared: all-or-nothing refusal.
    assert_eq!(
        put_json_as(&st, "/v1/cnar/1", &bob, br#"{"pub":"y","other":"z"}"#).await,
        StatusCode::FORBIDDEN
    );
    let (_, b) = get_as(&st, "/v1/cnar/1", &alice).await;
    assert!(
        !b.contains("\"x\"") && !b.contains("\"y\"") && !b.contains("other"),
        "nothing from a refused PUT persists: {b}"
    );
    // The owner holds both grants.
    assert_eq!(
        put_json_as(&st, "/v1/cnar/1", &alice, br#"{"pub":"mine"}"#).await,
        StatusCode::NO_CONTENT
    );
    let (_, b) = get_as(&st, "/v1/cnar/1", &alice).await;
    assert!(b.contains("mine"), "alice's value re-reads: {b}");
}

/// DATAPROP-NARROW-02: inside the grant the ACL still narrows. Once alice gives bob
/// object-level write, his `pub` write passes (ACL public) while `tight`
/// (write:[owner]) stays 403. PASSES for `tight` today; the `pub` half is the
/// over-tightening guard. (The first assertion in the previous test is the RED one.)
#[tokio::test]
async fn narrow_http_acl_still_narrows_inside_the_grant() {
    let obj = require!(read_artifact(OBJ), "obj_probe.wasm");
    let st = auth_state();
    let (alice, bob, _carol) = hb_cnar_fixture(&st, &obj).await;
    assert_eq!(
        put_json_as(
            &st,
            "/v1/cnar/1",
            &alice,
            br#"{"$policy":{"read":["public"],"write":["owner","sub:bob"],"delete":["owner"]}}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        put_json_as(&st, "/v1/cnar/1", &bob, br#"{"pub":"bobs"}"#).await,
        StatusCode::NO_CONTENT,
        "both grants admit bob"
    );
    assert_eq!(
        put_json_as(&st, "/v1/cnar/1", &bob, br#"{"tight":"no"}"#).await,
        StatusCode::FORBIDDEN,
        "the ACL (owner only) still narrows inside the object grant"
    );
}

/// Operator-declared ROOT variant on top of #279: the operator may declare at root
/// scope, but the declaration still cannot widen anyone's object. RED today: bob's
/// PUT on alice's object succeeds.
#[tokio::test]
async fn narrow_http_operator_root_declaration_cannot_widen() {
    let obj = require!(read_artifact(OBJ), "obj_probe.wasm");
    let st = with_reset_policy(auth_state(), &["sub:ops"]);
    let ops = tok("ops");
    let alice = tok("alice");
    let bob = tok("bob");
    deploy_demo_as(&st, "verb={id}:probe&kind=action&exec=public", &ops, &obj).await;
    assert_eq!(
        put_json_as(
            &st,
            "/v1/{id}:probe/props",
            &ops,
            br#"[{"name":"pub","acl":{"read":["public"],"write":["public"]}}]"#
        )
        .await,
        StatusCode::NO_CONTENT,
        "the operator may declare at root scope (#279)"
    );
    assert_eq!(
        put_json_as(&st, "/v1/anyobj", &alice, br#"{"seed":"0"}"#).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        put_json_as(&st, "/v1/anyobj", &bob, br#"{"pub":"x"}"#).await,
        StatusCode::FORBIDDEN,
        "a root-scope declaration may only narrow alice's object policy"
    );
}

/// DATAPROP-NARROW-03 body: the verb plane. Shared by the conditional and the
/// atomic-invocation test. bob invokes carol's public-execute verb bound to
/// `cnar/1` (bound `set`) and his own verb (`set-at`): both `forbidden`, nothing
/// persists; alice through the same verbs succeeds.
async fn hb_narrow_verb_plane(st: &Arc<AppState>, obj: &[u8], bound: bool) {
    let (alice, bob, _carol) = hb_cnar_fixture(st, obj).await;
    if bound {
        // Bound `set`.
        let (s, body) = post_as(st, "/v1/cnar/1:probe", &bob, b"set pub y").await;
        assert!(
            s == StatusCode::FORBIDDEN && body.contains("forbidden"),
            "bound set by a principal without the object grant: {s} {body}"
        );
    } else {
        // `set-at` from bob's own verb.
        deploy_demo_as(st, "verb=bobtool:probe&kind=action&exec=public", &bob, obj).await;
        let (s, body) = post_as(st, "/v1/bobtool:probe", &bob, b"setat cnar/1 pub z").await;
        assert!(
            s == StatusCode::FORBIDDEN && body.contains("forbidden"),
            "set-at by a principal without the object grant: {s} {body}"
        );
    }
    let (_, d) = get_as(st, "/v1/cnar/1", &alice).await;
    assert!(
        !d.contains("\"y\"") && !d.contains("\"z\"") && !d.contains("pub"),
        "refused verb writes persist nothing: {d}"
    );
    // The owner passes both grants through the same verb.
    let (s, body) = post_as(st, "/v1/cnar/1:probe", &alice, b"set pub mine").await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let (_, d) = get_as(st, "/v1/cnar/1", &alice).await;
    assert!(d.contains("mine"), "{d}");
}

#[tokio::test]
async fn narrow_http_verb_plane_bound_set_conditional() {
    let obj = require!(read_artifact(OBJ), "obj_probe.wasm");
    hb_narrow_verb_plane(&auth_state(), &obj, true).await;
}

#[tokio::test]
async fn narrow_http_verb_plane_set_at_conditional() {
    let obj = require!(read_artifact(OBJ), "obj_probe.wasm");
    hb_narrow_verb_plane(&auth_state(), &obj, false).await;
}

/// The same under `RESTACT_CONSISTENCY=atomic-invocation`: the buffer-time check and
/// the foreign-commit check (`wasm_exec.rs` ~1101 / ~1560) must both carry the grant.
#[tokio::test]
async fn narrow_http_verb_plane_bound_set_atomic_invocation() {
    let obj = require!(read_artifact(OBJ), "obj_probe.wasm");
    hb_narrow_verb_plane(&hb_atomic_auth_state(), &obj, true).await;
}

#[tokio::test]
async fn narrow_http_verb_plane_set_at_atomic_invocation() {
    let obj = require!(read_artifact(OBJ), "obj_probe.wasm");
    hb_narrow_verb_plane(&hb_atomic_auth_state(), &obj, false).await;
}

// ======================================================================
// Hardening batch (restact#261): `obj.query` must not leak through ordering.
// ======================================================================

const HB_QUERY_SRC: &str = r#"function invoke(i){ var o = JSON.parse(i); return JSON.stringify(obj.query(o)); }"#;

/// A JS auth state plus the deployed `ordq:run` query verb (public execute), and
/// three public-read objects `ordq/1..3` written by `writer`, each carrying a
/// read-hidden `secret` member (declared `read:[sub:alice]`) and a distinctive policy.
async fn hb_query_fixture(writer: &str) -> Option<Arc<AppState>> {
    let st = js_auth_state()?;
    let alice = tok("alice");
    let w = tok(writer);
    let (s, b) = upload_src_as(
        &st,
        "verb=ordq:run&kind=action&exec=public&lang=text/javascript",
        &alice,
        "text/javascript",
        HB_QUERY_SRC,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = upload_src_as(
        &st,
        "verb=ordq/{id}:decl&kind=action&exec=public&lang=text/javascript",
        &alice,
        "text/javascript",
        r#"function invoke(i){ return "x"; }"#,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    assert_eq!(
        put_json_as(
            &st,
            "/v1/ordq/{id}:decl/props",
            &alice,
            br#"[{"name":"secret","acl":{"read":["sub:alice"],"write":["public"]}}]"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
    // The root object must exist and be readable for the verb to bind under strict/implicit.
    for (id, sec) in [("1", "bbb"), ("2", "aaa"), ("3", "ccc")] {
        let body = format!(
            r#"{{"secret":"{sec}","note":"n","$policy":{{"read":["public"],"write":["owner","sub:zedmarker"],"delete":["owner"]}}}}"#
        );
        let s = put_json_as(&st, &format!("/v1/ordq/{id}"), &w, body.as_bytes()).await;
        assert_eq!(s, StatusCode::NO_CONTENT, "seed ordq/{id}");
    }
    Some(st)
}

/// #261: `orderBy:"$policy"` handed a non-manager the raw policy of every row in
/// `orderValue`. A reserved `$`-key must be refused (or order without returning the
/// value); in no case may the raw policy reach bob. RED today.
#[tokio::test]
async fn query_order_by_policy_does_not_leak_raw_policy() {
    let Some(st) = hb_query_fixture("alice").await else { return };
    let bob = tok("bob");
    let (s, body) = post_as(&st, "/v1/ordq:run", &bob, br#"{"prefix":"ordq/","orderBy":"$policy"}"#).await;
    assert!(
        !body.contains("zedmarker"),
        "orderBy:$policy leaked the raw policy to a non-manager ({s}): {body}"
    );
}

/// #261: `orderBy:"$provenance"` leaks who wrote each row and when. RED today.
#[tokio::test]
async fn query_order_by_provenance_does_not_leak_provenance() {
    let Some(st) = hb_query_fixture("zedwriter").await else { return };
    let bob = tok("bob");
    let (s, body) =
        post_as(&st, "/v1/ordq:run", &bob, br#"{"prefix":"ordq/","orderBy":"$provenance"}"#).await;
    assert!(
        !body.contains("zedwriter"),
        "orderBy:$provenance leaked the writer to a non-manager ({s}): {body}"
    );
}

/// #261: ordering by `$owner` (a reserved key) returns every row's owner. RED today.
#[tokio::test]
async fn query_order_by_owner_does_not_leak_owner() {
    let Some(st) = hb_query_fixture("zedwriter").await else { return };
    let bob = tok("bob");
    let (s, body) = post_as(&st, "/v1/ordq:run", &bob, br#"{"prefix":"ordq/","orderBy":"$owner"}"#).await;
    assert!(
        !body.contains("zedwriter"),
        "orderBy:$owner leaked the owner to a non-manager ({s}): {body}"
    );
}

/// #261: a member hidden by a property read ACL orders as ABSENT and never appears
/// in `orderValue`. bob cannot read `secret` (declared `read:[sub:alice]`); raw order
/// would be 2 (aaa), 1 (bbb), 3 (ccc) with the values exposed. Expected: no value in
/// the body and the rows in path order (all absent -> tied). RED today. The control
/// asserts alice, who CAN read it, still gets the real ordering.
#[tokio::test]
async fn query_order_by_read_hidden_member_orders_as_absent() {
    let Some(st) = hb_query_fixture("alice").await else { return };
    let bob = tok("bob");
    let (s, body) = post_as(&st, "/v1/ordq:run", &bob, br#"{"prefix":"ordq/","orderBy":"secret"}"#).await;
    assert_eq!(s, StatusCode::OK, "ordering by a hidden member is not an error: {body}");
    for v in ["aaa", "bbb", "ccc"] {
        assert!(!body.contains(v), "hidden value {v} leaked via orderValue: {body}");
    }
    let p1 = body.find("ordq/1").expect("row 1");
    let p2 = body.find("ordq/2").expect("row 2");
    let p3 = body.find("ordq/3").expect("row 3");
    assert!(
        p1 < p2 && p2 < p3,
        "all rows are tied (member absent for bob), so they come back in path order, not hidden-value order: {body}"
    );
    // Control: the reader of the member keeps the real ordering and value.
    let alice = tok("alice");
    let (s, body) = post_as(&st, "/v1/ordq:run", &alice, br#"{"prefix":"ordq/","orderBy":"secret"}"#).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert!(body.contains("aaa"), "alice reads secret: {body}");
    assert!(
        body.find("ordq/2").unwrap() < body.find("ordq/1").unwrap(),
        "alice's order follows the member: {body}"
    );
}

// ======================================================================
// Hardening batch (restact#257): a verb's own writes through the wasm host
// imports (`set`, `set-at`) must not create objects at the reserved delegation
// paths `tokens/grants[/…]` and `tokens/exchange[/…]` (ADR-0109 D12).
// ======================================================================

fn hb_state_with_store(atomic: bool) -> (Arc<AppState>, Arc<MemStore>) {
    let store = Arc::new(MemStore::new());
    let mut exec = WasmtimeExecutor::new(store.clone()).expect("exec");
    if atomic {
        exec.set_atomic_invocation(true);
    }
    (
        mk_state(Arc::new(exec), Some(TEST_SECRET.to_vec()), Default::default()),
        store,
    )
}

const HB_RESERVED: &[&str] = &[
    "tokens/grants",
    "tokens/grants/x",
    "tokens/grants/a/b",
    "tokens/exchange",
    "tokens/exchange/y",
    "/tokens/grants/lead",
];

/// `set-at` from a verb bound elsewhere: refused as a policy denial (403
/// `forbidden`), and no object appears at the path. RED today: it succeeds (200).
async fn hb_reserved_set_at(atomic: bool) {
    let obj = require!(read_artifact(OBJ), "obj_probe.wasm");
    let (st, store) = hb_state_with_store(atomic);
    let alice = tok("alice");
    deploy_demo_as(&st, "verb=tool:probe&kind=action&exec=public", &alice, &obj).await;
    for p in HB_RESERVED {
        let cmd = format!("setat {p} k v");
        let (s, body) = post_as(&st, "/v1/tool:probe", &alice, cmd.as_bytes()).await;
        assert!(
            s == StatusCode::FORBIDDEN && body.contains("forbidden"),
            "set-at into reserved path {p:?} must be refused like a policy denial, got {s}: {body}"
        );
        let stored = store
            .get_attrs(p.trim_matches('/'))
            .map(|a| !a.is_empty())
            .unwrap_or(false);
        assert!(!stored, "an object was created at reserved path {p:?}");
    }
}

#[tokio::test]
async fn reserved_delegation_paths_refuse_verb_set_at_conditional() {
    hb_reserved_set_at(false).await;
}

#[tokio::test]
async fn reserved_delegation_paths_refuse_verb_set_at_atomic_invocation() {
    hb_reserved_set_at(true).await;
}

/// Bound `set`: a verb whose OWN bound object is a reserved path. The verb is deployed
/// on `tokens/grants/x` (the implicit binding admits the deploy; the HTTP route is
/// shadowed by the grants handlers, so it is reached through `compose` from a plain
/// verb), then writes `set k v`. The write must be refused like a policy denial and
/// create no object. RED today.
async fn hb_reserved_bound_set(atomic: bool) {
    let obj = require!(read_artifact(OBJ), "obj_probe.wasm");
    let (st, store) = hb_state_with_store(atomic);
    let alice = tok("alice");
    for p in ["tokens/grants/x", "tokens/exchange/y"] {
        let (s, b) = upload_as(&st, &format!("verb={p}:probe&kind=action&exec=public"), &alice, &obj).await;
        assert_eq!(s, StatusCode::CREATED, "deploy under {p}: {b}");
    }
    let (s, b) = upload_as(
        &st,
        "verb=tool:probe&kind=action&exec=public&calls=tokens/grants/x:probe,tokens/exchange/y:probe",
        &alice,
        &obj,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    for p in ["tokens/grants/x", "tokens/exchange/y"] {
        let (s, body) =
            post_as(&st, "/v1/tool:probe", &alice, format!("call {p}:probe set k v").as_bytes()).await;
        assert!(
            s != StatusCode::OK,
            "bound set on reserved path {p:?} must be refused like a policy denial, got {s}: {body}"
        );
        let stored = store.get_attrs(p).map(|a| !a.is_empty()).unwrap_or(false);
        assert!(!stored, "bound set created an object at reserved path {p:?}");
    }
}

#[tokio::test]
async fn reserved_delegation_paths_refuse_verb_bound_set_conditional() {
    hb_reserved_bound_set(false).await;
}

#[tokio::test]
async fn reserved_delegation_paths_refuse_verb_bound_set_atomic_invocation() {
    hb_reserved_bound_set(true).await;
}

/// Control: an ordinary path next to the reserved ones is still writable by the same
/// verb (the refusal is the reservation, not a blanket `tokens/` block).
#[tokio::test]
async fn reserved_delegation_paths_do_not_block_neighbours() {
    let obj = require!(read_artifact(OBJ), "obj_probe.wasm");
    let (st, _store) = hb_state_with_store(false);
    let alice = tok("alice");
    deploy_demo_as(&st, "verb=tool:probe&kind=action&exec=public", &alice, &obj).await;
    for p in ["tokens/other", "tokens/grantsx", "tokens/exchanges"] {
        let (s, body) = post_as(&st, "/v1/tool:probe", &alice, format!("setat {p} k v").as_bytes()).await;
        assert_eq!(s, StatusCode::OK, "{p}: {body}");
    }
}

// ======================================================================
// Hardening batch (restact#262): the object size caps (key count, bytes) apply to
// a verb's bound `obj.set` at EVERY consistency level, with the same refusal as the
// data-plane PUT. One under the cap passes; one over is refused.
// ======================================================================

const HB_CAP_KEYS: usize = 1024; // wasm_exec::types::MAX_OBJECT_KEYS
const HB_CAP_BYTES: usize = 1024 * 1024; // wasm_exec::types::MAX_OBJECT_BYTES

/// Seed `capobj` (owner alice) with exactly `keys` stored members counting `$owner`
/// (and no provenance record, which the cap excludes), whose serialized size is
/// `bytes` (`sum(key.len + value.len)`).
fn hb_seed_capped(store: &Arc<MemStore>, keys: usize, bytes: usize) {
    use crate::store::Store as _;
    let mut attrs = std::collections::BTreeMap::new();
    attrs.insert("$owner".to_string(), "alice".to_string());
    let mut used = "$owner".len() + "alice".len();
    for i in 0..keys.saturating_sub(1) {
        let k = format!("k{i:04}");
        used += k.len();
        attrs.insert(k, String::new());
    }
    // Pad one member so the total is exactly `bytes`.
    assert!(used <= bytes, "fixture: {used} > {bytes}");
    attrs.insert("k0000".to_string(), "p".repeat(bytes - used));
    store.put_attrs("capobj", &attrs).expect("seed capobj");
}

async fn hb_cap_run(atomic: bool, keys: usize, bytes: usize, cmd: &str) -> (StatusCode, String, Arc<MemStore>, Arc<AppState>) {
    let obj = read_artifact(OBJ).expect("obj_probe.wasm");
    let (st, store) = hb_state_with_store(atomic);
    let alice = tok("alice");
    hb_seed_capped(&store, keys, bytes);
    deploy_demo_as(&st, "verb=capobj:probe&kind=action&exec=public", &alice, &obj).await;
    deploy_demo_as(&st, "verb=captool:probe&kind=action&exec=public", &alice, &obj).await;
    // `setat capobj …` is driven from a verb bound elsewhere (a FOREIGN write); the
    // plain commands run against the verb bound to `capobj` itself.
    let route = if cmd.starts_with("setat") { "/v1/captool:probe" } else { "/v1/capobj:probe" };
    let (s, b) = post_as(&st, route, &alice, cmd.as_bytes()).await;
    (s, b, store, st)
}

async fn hb_key_cap(atomic: bool, foreign: bool) {
    let (set_new, set_old) = if foreign {
        ("setat capobj newkey v", "setat capobj k0001 v")
    } else {
        ("set newkey v", "set k0001 v")
    };
    if read_artifact(OBJ).is_none() {
        crate::require_artifact::missing(crate::require_artifact::Artifact::Demo, "obj_probe.wasm");
        return;
    }
    // One UNDER the cap: 1022 stored members + `$owner`... then adding one => exactly at the cap: passes.
    let (s, b, _, _) = hb_cap_run(atomic, HB_CAP_KEYS - 1, 16384, set_new).await;
    assert_eq!(s, StatusCode::OK, "adding the {HB_CAP_KEYS}th key is within the cap: {b}");
    // Overwriting an existing key at the cap adds no key: passes.
    let (s, b, _, _) = hb_cap_run(atomic, HB_CAP_KEYS, 16384, set_old).await;
    assert_eq!(s, StatusCode::OK, "overwrite at the cap: {b}");
    // One OVER the cap: refused with the data plane's status, nothing stored.
    let (s, b, store, st) = hb_cap_run(atomic, HB_CAP_KEYS, 16384, set_new).await;
    let put = put_json_as(&st, "/v1/capobj", &tok("alice"), br#"{"newkey":"v"}"#).await;
    assert_eq!(put, StatusCode::PAYLOAD_TOO_LARGE, "sanity: the data-plane PUT refuses with 413");
    assert!(
        s != StatusCode::OK && b.contains("object-too-large"),
        "the verb's write must be refused with the cap error (the PUT's 413 surfaces from a verb as \
         422 object-too-large, as a foreign set-at already does), got {s}: {b}"
    );
    use crate::store::Store as _;
    assert!(
        !store.get_attrs("capobj").unwrap().contains_key("newkey"),
        "the refused set stored nothing"
    );
}

async fn hb_byte_cap(atomic: bool, foreign: bool) {
    let cmd = if foreign { "setat capobj k vvv" } else { "set k vvv" };
    if read_artifact(OBJ).is_none() {
        crate::require_artifact::missing(crate::require_artifact::Artifact::Demo, "obj_probe.wasm");
        return;
    }
    // `set k vvv`: adds "k".len()+"vvv".len() == 4 bytes. At cap-4 it lands exactly on the cap.
    let (s, b, _, _) = hb_cap_run(atomic, 8, HB_CAP_BYTES - 4, cmd).await;
    assert_eq!(s, StatusCode::OK, "landing exactly on the byte cap passes: {b}");
    let (s, b, store, st) = hb_cap_run(atomic, 8, HB_CAP_BYTES - 3, cmd).await;
    let big = r#"{"k":"vvv"}"#.to_string();
    let put = put_json_as(&st, "/v1/capobj", &tok("alice"), big.as_bytes()).await;
    assert_eq!(put, StatusCode::PAYLOAD_TOO_LARGE, "sanity: the data-plane PUT refuses with 413");
    assert!(
        s != StatusCode::OK && b.contains("object-too-large"),
        "one byte over the cap must be refused with the cap error (422 object-too-large from a verb), got {s}: {b}"
    );
    use crate::store::Store as _;
    assert!(
        !store.get_attrs("capobj").unwrap().contains_key("k"),
        "the refused set stored nothing"
    );
}

/// Seed `@shared/capobj` (the component-private state of the verb deployed at `capobj`)
/// with exactly `keys` members whose serialized size is `bytes`.
fn s450_seed_shared(store: &Arc<MemStore>, keys: usize, bytes: usize) {
    use crate::store::Store as _;
    let mut attrs = std::collections::BTreeMap::new();
    let mut used = 0usize;
    // No `$owner` in shared state, so `keys` members means `keys` loop iterations.
    for i in 0..keys {
        let k = format!("k{i:04}");
        used += k.len();
        attrs.insert(k, String::new());
    }
    assert!(used <= bytes, "fixture: {used} > {bytes}");
    attrs.insert("k0000".to_string(), "p".repeat(bytes - used));
    store.put_attrs("@shared/capobj", &attrs).expect("seed @shared/capobj");
}

/// restact#450: a verb's `set` of a SHARED-scope declared property skips the per-object
/// size caps that the bound object's own `set` runs. The shared state is a stored object
/// like any other, so over either cap the write is refused in the bound object's shape
/// (422 `object-too-large`) and nothing is stored.
async fn s450_shared_cap(atomic: bool, keys: usize, bytes: usize, cmd: &str, key: &str, refused: bool) {
    let obj = read_artifact(OBJ).expect("obj_probe.wasm");
    let (st, store) = hb_state_with_store(atomic);
    let alice = tok("alice");
    hb_seed_capped(&store, 4, 1024);
    s450_seed_shared(&store, keys, bytes);
    deploy_demo_as(&st, "verb=capobj:probe&kind=action&exec=public", &alice, &obj).await;
    let declared = br#"[{"name":"newkey","scope":"shared"},{"name":"k0001","scope":"shared"},{"name":"k","scope":"shared"}]"#;
    assert_eq!(put_json_as(&st, "/v1/capobj:probe/props", &alice, declared).await, StatusCode::NO_CONTENT);
    let (s, b) = post_as(&st, "/v1/capobj:probe", &alice, cmd.as_bytes()).await;
    use crate::store::Store as _;
    let stored = store.get_attrs("@shared/capobj").unwrap();
    if refused {
        assert!(
            s != StatusCode::OK && b.contains("object-too-large"),
            "a shared-scope write over the cap must be refused with the cap error, got {s}: {b}"
        );
        assert!(!stored.contains_key(key), "the refused shared write stored nothing");
    } else {
        assert_eq!(s, StatusCode::OK, "control: a shared write exactly on the cap passes: {b}");
        assert!(stored.contains_key(key), "control: the in-cap shared write is stored");
    }
}

#[tokio::test]
async fn s450_shared_set_key_cap_conditional() {
    if read_artifact(OBJ).is_none() {
        return crate::require_artifact::missing(crate::require_artifact::Artifact::Demo, "obj_probe.wasm");
    }
    s450_shared_cap(false, HB_CAP_KEYS - 1, 16384, "set newkey v", "newkey", false).await;
    s450_shared_cap(false, HB_CAP_KEYS, 16384, "set newkey v", "newkey", true).await;
}

#[tokio::test]
async fn s450_shared_set_key_cap_atomic_invocation() {
    if read_artifact(OBJ).is_none() {
        return crate::require_artifact::missing(crate::require_artifact::Artifact::Demo, "obj_probe.wasm");
    }
    s450_shared_cap(true, HB_CAP_KEYS - 1, 16384, "set newkey v", "newkey", false).await;
    s450_shared_cap(true, HB_CAP_KEYS, 16384, "set newkey v", "newkey", true).await;
}

#[tokio::test]
async fn s450_shared_set_byte_cap_conditional() {
    if read_artifact(OBJ).is_none() {
        return crate::require_artifact::missing(crate::require_artifact::Artifact::Demo, "obj_probe.wasm");
    }
    // `set k vvv` adds "k".len()+"vvv".len() == 4 bytes: cap-4 lands exactly on the cap.
    s450_shared_cap(false, 8, HB_CAP_BYTES - 4, "set k vvv", "k", false).await;
    s450_shared_cap(false, 8, HB_CAP_BYTES - 3, "set k vvv", "k", true).await;
}

#[tokio::test]
async fn s450_shared_set_byte_cap_atomic_invocation() {
    if read_artifact(OBJ).is_none() {
        return crate::require_artifact::missing(crate::require_artifact::Artifact::Demo, "obj_probe.wasm");
    }
    s450_shared_cap(true, 8, HB_CAP_BYTES - 4, "set k vvv", "k", false).await;
    s450_shared_cap(true, 8, HB_CAP_BYTES - 3, "set k vvv", "k", true).await;
}

/// RED today: the conditional bound `set` never runs the caps.
#[tokio::test]
async fn object_key_cap_applies_to_bound_set_conditional() {
    hb_key_cap(false, false).await;
}

#[tokio::test]
async fn object_byte_cap_applies_to_bound_set_conditional() {
    hb_byte_cap(false, false).await;
}

/// Control: the atomic-invocation path already enforces the caps (passes today).
#[tokio::test]
async fn object_key_cap_applies_to_bound_set_atomic_invocation() {
    hb_key_cap(true, false).await;
}

#[tokio::test]
async fn object_byte_cap_applies_to_bound_set_atomic_invocation() {
    hb_byte_cap(true, false).await;
}

/// Controls: a FOREIGN `set-at` already enforces both caps at both levels (these pass
/// today and must keep passing once the bound `set` is fixed).
#[tokio::test]
async fn object_caps_apply_to_set_at_conditional() {
    hb_key_cap(false, true).await;
    hb_byte_cap(false, true).await;
}

#[tokio::test]
async fn object_caps_apply_to_set_at_atomic_invocation() {
    hb_key_cap(true, true).await;
    hb_byte_cap(true, true).await;
}

// ======================================================================
// Hardening fix round 1, C1 (ruling 124 / ADR-0112 D5): a verb's OWN creating
// write must not lock it out of declared members of the object it is creating.
// `$owner` is stamped only at commit, so every buffered check inside the
// invocation has to treat the PENDING CREATOR (the invocation's effective
// writer) as the object's ACL `owner`.
// ======================================================================

/// The JS state for the C1 tests at the requested consistency level, or `None`
/// (skip) when the js-runner artifact is absent.
fn hb_c1_state(atomic: bool) -> Option<Arc<AppState>> {
    if atomic {
        js_atomic_state()
    } else {
        js_auth_state()
    }
}

/// Deploy a JS verb as `who` (public execute) and declare `props_json` on its route.
async fn hb_c1_deploy(st: &Arc<AppState>, who: &str, route: &str, src: &str, props_json: &str) {
    let (s, b) = upload_src_as(
        st,
        &format!("verb={route}&kind=action&exec=public&lang=text/javascript"),
        who,
        "text/javascript",
        src,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    assert_eq!(
        put_json_as(st, &format!("/v1/{route}/props"), who, props_json.as_bytes()).await,
        StatusCode::NO_CONTENT
    );
}

/// Two bound `set`s of default-ACL (`write:[owner]`) declared members of a NEW
/// object, then a re-set of the first: all three must succeed.
async fn hb_c1_two_sets(atomic: bool) {
    let Some(st) = hb_c1_state(atomic) else { return };
    let alice = tok("alice");
    hb_c1_deploy(
        &st,
        &alice,
        "pnew/{id}:two",
        r#"function invoke(i){ obj.set("a","1"); obj.set("b","2"); obj.set("a","3"); return obj.get("a")+","+obj.get("b"); }"#,
        r#"[{"name":"a"},{"name":"b"}]"#,
    )
    .await;
    let (s, b) = post_as(&st, "/v1/pnew/1:two", &alice, b"").await;
    assert_eq!(s, StatusCode::OK, "the creating verb's own declared writes: {b}");
    assert!(b.contains("3,2"), "{b}");
    let (s, d) = get_as(&st, "/v1/pnew/1", &alice).await;
    assert_eq!(s, StatusCode::OK, "{d}");
    assert!(d.contains("\"a\":\"3\"") && d.contains("\"b\":\"2\""), "{d}");
}

#[tokio::test]
async fn c1_creating_verb_may_set_two_declared_members_conditional() {
    hb_c1_two_sets(false).await;
}

#[tokio::test]
async fn c1_creating_verb_may_set_two_declared_members_atomic_invocation() {
    hb_c1_two_sets(true).await;
}

/// A just-written `read:[owner]` declared member reads back inside the invocation.
async fn hb_c1_readback(atomic: bool) {
    let Some(st) = hb_c1_state(atomic) else { return };
    let alice = tok("alice");
    hb_c1_deploy(
        &st,
        &alice,
        "prb/{id}:rw",
        r#"function invoke(i){ obj.set("c","secret"); return "got=" + obj.get("c"); }"#,
        r#"[{"name":"c","acl":{"read":["owner"],"write":["owner"]}}]"#,
    )
    .await;
    let (s, b) = post_as(&st, "/v1/prb/1:rw", &alice, b"").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b.contains("got=secret"), "read-back of the verb's own write: {b}");
}

#[tokio::test]
async fn c1_just_written_owner_read_member_reads_back_conditional() {
    hb_c1_readback(false).await;
}

#[tokio::test]
async fn c1_just_written_owner_read_member_reads_back_atomic_invocation() {
    hb_c1_readback(true).await;
}

/// A declared `inherit`+`default` member seeds the snapshot; the FIRST write of
/// another default-ACL declared member on the fresh object must still succeed.
async fn hb_c1_inherit_default(atomic: bool) {
    let Some(st) = hb_c1_state(atomic) else { return };
    let alice = tok("alice");
    hb_c1_deploy(
        &st,
        &alice,
        "pinh/{id}:one",
        r#"function invoke(i){ obj.set("a","1"); return obj.get("a")+","+obj.get("c"); }"#,
        r#"[{"name":"a"},{"name":"c","inherit":true,"default":"d"}]"#,
    )
    .await;
    let (s, b) = post_as(&st, "/v1/pinh/1:one", &alice, b"").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b.contains("1,d"), "{b}");
}

#[tokio::test]
async fn c1_inherit_default_seed_does_not_block_first_declared_write_conditional() {
    hb_c1_inherit_default(false).await;
}

#[tokio::test]
async fn c1_inherit_default_seed_does_not_block_first_declared_write_atomic_invocation() {
    hb_c1_inherit_default(true).await;
}

/// The atomic FOREIGN buffer: two `set-at`s of declared default-ACL members of a
/// new foreign object.
#[tokio::test]
async fn c1_foreign_set_at_two_declared_members_atomic_invocation() {
    let Some(st) = hb_c1_state(true) else { return };
    let alice = tok("alice");
    hb_c1_deploy(
        &st,
        &alice,
        "pfor/{id}:decl",
        r#"function invoke(i){ return "decl"; }"#,
        r#"[{"name":"a"},{"name":"b"}]"#,
    )
    .await;
    let (s, b) = upload_src_as(
        &st,
        "verb=pdrv:go&kind=action&exec=public&lang=text/javascript",
        &alice,
        "text/javascript",
        r#"function invoke(i){ obj.setAt("pfor/1","a","1"); obj.setAt("pfor/1","b","2"); return "ok"; }"#,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = post_as(&st, "/v1/pdrv:go", &alice, b"").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (_, d) = get_as(&st, "/v1/pfor/1", &alice).await;
    assert!(d.contains("\"a\":\"1\"") && d.contains("\"b\":\"2\""), "{d}");
}

// =========================================================================
// restact#205 / #308 pins (sec/object-core)
// =========================================================================

/// restact#205: an HS256 state with inheritance whose store is a [`FaultStore`].
fn auth_state_inherit_faulty() -> (Arc<AppState>, Arc<crate::fault_store_tests::FaultStore>) {
    let fs = crate::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
    let store: Arc<dyn crate::store::Store> = fs.clone();
    let mut exec = WasmtimeExecutor::new(store).expect("exec");
    exec.set_policy_inheritance(true);
    let mut st = mk_state(Arc::new(exec), Some(TEST_SECRET.to_vec()), Default::default());
    Arc::get_mut(&mut st).expect("sole owner").policy_inheritance = true;
    (st, fs)
}

/// restact#205 over HTTP: while a governing ancestor's record errors at the store,
/// the object plane answers a 5xx (a store fault), never `200` with the public
/// default and never the misleading `404`; a create under it is not accepted either.
#[tokio::test]
async fn issue_205_ancestor_store_fault_answers_5xx_not_the_public_default() {
    let (st, fs) = auth_state_inherit_faulty();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    assert_eq!(
        put_json_as(
            &st,
            "/v1/ws",
            &alice,
            br#"{"$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        put_json_as(&st, "/v1/ws/p1", &alice, br#"{"body":"SECRET205"}"#).await,
        StatusCode::NO_CONTENT
    );
    // Control (no fault): the anchor hides ws/p1 from a stranger; the owner reads it.
    assert_eq!(get_as(&st, "/v1/ws/p1", &bob).await.0, StatusCode::NOT_FOUND);
    assert_eq!(get(&st, "/v1/ws/p1").await.0, StatusCode::NOT_FOUND);
    assert_eq!(get_as(&st, "/v1/ws/p1", &alice).await.0, StatusCode::OK);

    fs.fail_get_attrs("ws");
    for (who, tok) in [("bob", Some(&bob)), ("anonymous", None)] {
        let (s, body) = match tok {
            Some(t) => get_as(&st, "/v1/ws/p1", t).await,
            None => get(&st, "/v1/ws/p1").await,
        };
        assert!(!body.contains("SECRET205"), "{who}: the public default leaked the body: {body}");
        assert!(
            s.is_server_error(),
            "{who}: an unreadable ancestor is a store fault (5xx), got {s} {body}"
        );
    }
    assert!(fs.injected() > 0, "the injected ancestor fault was never exercised");
    // A create under the unreadable anchor must not be accepted.
    let s = put_json_as(&st, "/v1/ws/new1", &bob, br#"{"body":"sneak"}"#).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "a create under an unresolvable anchor is a 503");
    fs.heal();
    assert_eq!(get_as(&st, "/v1/ws/new1", &alice).await.0, StatusCode::NOT_FOUND, "nothing was stored");
}

/// A bodiless request with a bearer token (e.g. `DELETE`); returns the status.
async fn send_method_as(state: &Arc<AppState>, method: &str, uri: &str, token: &str) -> StatusCode {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    send(state, req).await.0
}

/// Drain an SSE body until `quiet_ms` passes with no chunk (or it ends).
async fn sse_drain(stream: &mut axum::body::BodyDataStream, quiet_ms: u64) -> String {
    use tokio_stream::StreamExt;
    let mut text = String::new();
    while let Ok(Some(Ok(chunk))) =
        tokio::time::timeout(std::time::Duration::from_millis(quiet_ms), stream.next()).await
    {
        text.push_str(&String::from_utf8_lossy(&chunk));
    }
    text
}

/// Open an authenticated SSE subscribe on `topic` (exact, no `scope=subtree`).
async fn sse_open_as(st: &Arc<AppState>, topic: &str, token: &str) -> axum::body::BodyDataStream {
    let req = Request::builder()
        .method("GET")
        .uri(format!("/v1/{topic}"))
        .header(header::ACCEPT, "text/event-stream")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let resp = router(st).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "subscribe to {topic}");
    resp.into_body().into_data_stream()
}

/// restact#308: an open exact-topic stream re-checks read PER EVENT. Bob may read
/// `room/rev` when he subscribes; alice then revokes him; an event published after
/// the revocation must not reach his still-open stream, while alice's stream (the
/// proof the event was published and the stream machinery is live) gets it.
#[tokio::test]
async fn issue_308_exact_topic_stream_stops_delivering_after_read_revocation() {
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    assert_eq!(
        put_json_as(
            &st,
            "/v1/room/rev",
            &alice,
            br#"{"k":"v","$policy":{"read":["owner","sub:bob"]}}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
    let mut bob_stream = sse_open_as(&st, "room/rev", &bob).await;
    let mut alice_stream = sse_open_as(&st, "room/rev", &alice).await;
    // Drain the replay of the creating PUT's lifecycle event on both.
    let _ = sse_drain(&mut bob_stream, 300).await;
    let _ = sse_drain(&mut alice_stream, 300).await;

    // Control: while bob may read, he receives live events.
    st.event_bus.publish("room/rev", "before", "{\"n\":1}");
    let b = read_until(&mut bob_stream, "before").await;
    assert!(b.contains("before"), "control: bob receives events while he may read: {b:?}");
    let _ = sse_drain(&mut alice_stream, 300).await;

    // Alice revokes bob.
    assert_eq!(
        put_json_as(&st, "/v1/room/rev", &alice, br#"{"$policy":{"read":["owner"]}}"#).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(get_as(&st, "/v1/room/rev", &bob).await.0, StatusCode::NOT_FOUND, "bob is revoked");
    // Drop whatever the revoking write itself published, then publish a guest event.
    let _ = sse_drain(&mut alice_stream, 300).await;
    let _ = sse_drain(&mut bob_stream, 300).await;
    st.event_bus.publish("room/rev", "after", "{\"secret\":\"POST_REVOKE\"}");

    // The owner's stream gets it: the intercept is live and the event was published.
    let a = read_until(&mut alice_stream, "event: after").await;
    assert!(a.contains("after"), "alice's stream receives the post-revocation event: {a:?}");
    // The revoked reader's open stream must not.
    // No sentinel here: the revoked reader's stream is gated for every frame on the topic,
    // so alice's receipt above is the proof the event was published and the machinery is live.
    let b = sse_drain(&mut bob_stream, 800).await;
    assert!(
        !b.contains("POST_REVOKE") && !b.contains("event: after") && !b.contains("event:after"),
        "a revoked reader must stop receiving the topic's events: {b:?}"
    );
}

/// restact#308 decision (orchestrator): a topic-self `onDelete` carrying NO
/// pre-delete snapshot (every `onDelete` on PostgreSQL, ADR-0110 residual 1) is
/// ADMITTED to an exact-topic subscriber who was gated at open. PASSES today and
/// must keep passing once the per-event gate lands: it pins the carve-out so the
/// gate cannot regress the subscriber's own object's deletion.
#[tokio::test]
async fn issue_308_topic_self_ondelete_without_a_snapshot_is_still_delivered() {
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    assert_eq!(
        put_json_as(&st, "/v1/room/gone", &alice, br#"{"k":"v"}"#).await,
        StatusCode::NO_CONTENT
    );
    let mut bob_stream = sse_open_as(&st, "room/gone", &bob).await;
    let _ = sse_drain(&mut bob_stream, 300).await;
    // The object is deleted (as on a PG node, where the origin's own event carries no
    // snapshot). Nothing reaches `st.event_bus` from this DELETE; the drain is a
    // harmless guard, and only the hand-published marker frame below can satisfy the
    // assertion.
    assert_eq!(
        send_method_as(&st, "DELETE", "/v1/room/gone", &alice).await,
        StatusCode::NO_CONTENT
    );
    let _ = sse_drain(&mut bob_stream, 600).await;
    // Now the PG shape: an onDelete with NO carried snapshot and a unique marker. Only
    // the carve-out admits it (`event_read_gate` alone answers no-pre-delete-snapshot).
    st.event_bus.publish(
        "room/gone",
        "onDelete",
        "{\"event\":\"onDelete\",\"object\":\"room/gone\",\"tag\":\"pg-shape-308\"}",
    );
    let b = read_until(&mut bob_stream, "pg-shape-308").await;
    assert!(
        b.contains("pg-shape-308"),
        "a snapshot-less topic-self onDelete must still reach the subscriber: {b:?}"
    );
}

/// restact#308: an `onDelete` whose carried snapshot DENIES the subscriber is
/// suppressed on an exact-topic stream (as `event_read_gate` already does for the
/// subtree scope), while one whose snapshot admits him is delivered (the control
/// that proves the intercept fired).
#[tokio::test]
async fn issue_308_exact_topic_ondelete_snapshot_gate_matches_the_subtree_branch() {
    let st = auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    assert_eq!(
        put_json_as(&st, "/v1/room/snap", &alice, br#"{"k":"v"}"#).await,
        StatusCode::NO_CONTENT
    );
    let mut bob_stream = sse_open_as(&st, "room/snap", &bob).await;
    let _ = sse_drain(&mut bob_stream, 300).await;
    let snap = |read: &str| {
        let mut m = std::collections::BTreeMap::new();
        m.insert("$owner".to_string(), "alice".to_string());
        m.insert("$policy".to_string(), format!(r#"{{"read":["{read}"]}}"#));
        m.insert("k".to_string(), "v".to_string());
        Arc::new(m)
    };
    // Snapshot admits public: delivered (control).
    st.event_bus.publish_delete("room/snap", "onDelete", "{\"tag\":\"ADMIT\"}", snap("public"));
    let b = read_until(&mut bob_stream, "ADMIT").await;
    assert!(b.contains("ADMIT"), "control: a snapshot that admits bob is delivered: {b:?}");
    // Snapshot owner-only: bob may not have read it, so no frame.
    st.event_bus.publish_delete("room/snap", "onDelete", "{\"tag\":\"DENY\"}", snap("owner"));
    let b = read_through_sentinel(&st, &mut bob_stream, "room/snap").await;
    assert!(!b.contains("DENY"), "an onDelete whose snapshot denies bob must be suppressed: {b:?}");
}

// ---- restact#205 (review I3): every object-plane surface answers a store fault, not a denial ----

/// Seed `ws` (owner-only inherit anchor) + `ws/p1`, then fault `ws`. Returns the state,
/// fault handle and alice's token (the anchor's owner, who WOULD be admitted healthy).
async fn faulted_anchor() -> (Arc<AppState>, Arc<crate::fault_store_tests::FaultStore>, String) {
    let (st, fs) = auth_state_inherit_faulty();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    assert_eq!(
        put_json_as(
            &st,
            "/v1/ws",
            &alice,
            br#"{"$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(put_json_as(&st, "/v1/ws/p1", &alice, br#"{"body":"v"}"#).await, StatusCode::NO_CONTENT);
    fs.fail_get_attrs("ws");
    (st, fs, alice)
}

#[tokio::test]
async fn issue_205_update_under_a_faulted_anchor_is_503_and_changes_nothing() {
    let (st, fs, alice) = faulted_anchor().await;
    let s = put_json_as(&st, "/v1/ws/p1", &alice, br#"{"body":"changed"}"#).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
    assert!(fs.injected() > 0, "fault never exercised");
    fs.heal();
    let (_, d) = get_as(&st, "/v1/ws/p1", &alice).await;
    assert!(d.contains("\"body\":\"v\""), "{d}");
}

/// Review M1: the object's OWN record failing on the reload under the write lock is a
/// store fault (503), not a "guest trapped" 500 carrying the raw error.
#[tokio::test]
async fn issue_205_update_with_an_unreadable_own_record_is_503() {
    let (st, fs, alice) = faulted_anchor().await;
    fs.heal();
    fs.fail_get_attrs("ws/p1");
    let (s, _, body) = send(
        &st,
        Request::builder()
            .method("PUT")
            .uri("/v1/ws/p1")
            .header(header::AUTHORIZATION, format!("Bearer {alice}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"body":"x"}"#))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
    let body = String::from_utf8_lossy(&body);
    assert!(!body.contains("injected transient"), "the raw store error must not reach the client: {body}");
    assert!(fs.injected() > 0);
}

#[tokio::test]
async fn issue_205_delete_under_a_faulted_anchor_is_503_and_deletes_nothing() {
    let (st, fs, alice) = faulted_anchor().await;
    assert_eq!(send_method_as(&st, "DELETE", "/v1/ws/p1", &alice).await, StatusCode::SERVICE_UNAVAILABLE);
    // The object's OWN record erroring is a fault too, not "absent".
    fs.heal();
    fs.fail_get_attrs("ws/p1");
    assert_eq!(send_method_as(&st, "DELETE", "/v1/ws/p1", &alice).await, StatusCode::SERVICE_UNAVAILABLE);
    assert!(fs.injected() > 0);
    fs.heal();
    assert_eq!(get_as(&st, "/v1/ws/p1", &alice).await.0, StatusCode::OK, "still there");
}

#[tokio::test]
async fn issue_205_meta_policy_and_provenance_under_a_faulted_anchor_are_503() {
    let (st, fs, alice) = faulted_anchor().await;
    assert_eq!(get_as(&st, "/v1/ws/p1?meta=policy", &alice).await.0, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(get_as(&st, "/v1/ws/p1?meta=provenance", &alice).await.0, StatusCode::SERVICE_UNAVAILABLE);
    assert!(fs.injected() > 0);
    fs.heal();
    assert_eq!(get_as(&st, "/v1/ws/p1?meta=policy", &alice).await.0, StatusCode::OK);
}

#[tokio::test]
async fn issue_205_sse_open_under_a_faulted_anchor_is_503() {
    let (st, fs, alice) = faulted_anchor().await;
    let req = Request::builder()
        .method("GET")
        .uri("/v1/ws/p1")
        .header(header::ACCEPT, "text/event-stream")
        .header(header::AUTHORIZATION, format!("Bearer {alice}"))
        .body(Body::empty())
        .unwrap();
    let resp = router(&st).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(fs.injected() > 0);
}

/// Listing / query keep omitting rows they cannot resolve (200), as for any unreadable row.
#[tokio::test]
async fn issue_205_listing_omits_rows_under_a_faulted_anchor() {
    let (st, fs, _alice) = faulted_anchor().await;
    let al = crate::auth::Principal { subject: Some("alice".into()), ..Default::default() };
    let rows = |st: &Arc<AppState>| {
        st.exec.query_objects("ws/", None, false, None, 50, None, &al).expect("untokened").0.len()
    };
    fs.heal();
    assert_eq!(rows(&st), 1, "control: the owner lists ws/p1");
    fs.fail_get_attrs("ws");
    assert_eq!(rows(&st), 0, "a row whose governance cannot be resolved is omitted");
    assert!(fs.injected() > 0);
}

// ---- restact#327 (review I2): the guest's set/set-at is refused AT THE CALL ----

fn js_birth_state(atomic: bool) -> Option<Arc<AppState>> {
    if !artifact(JS_RUNNER).exists() {
        require_js_or_skip("js-runner unavailable");
        return None;
    }
    let mut exec = WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("exec");
    exec.set_atomic_invocation(atomic);
    exec.set_egress_connector_prefix(Some("ws/{ws}/connectors".to_string()));
    let st = mk_state(Arc::new(exec), Some(TEST_SECRET.to_vec()), Default::default());
    crate::bootstrap::bootstrap_js_runner(&st, artifact(JS_RUNNER).to_str().unwrap());
    Some(st)
}

async fn birth_327(atomic: bool, foreign: bool) {
    let Some(st) = js_birth_state(atomic) else { return };
    let alice = tok("alice");
    let src = if foreign {
        r#"function invoke(i){ obj.setAt("ws/1/connectors/c1","k","v"); return "ok"; }"#
    } else {
        r#"function invoke(i){ obj.set("k","v"); return "ok"; }"#
    };
    let route = if foreign { "bdrv:go".to_string() } else { "ws/{w}/connectors/{id}:go".to_string() };
    hb_c1_deploy(&st, &alice, &route, src, r#"[{"name":"k"}]"#).await;
    let uri = if foreign { "/v1/bdrv:go" } else { "/v1/ws/1/connectors/c1:go" };
    let (s, b) = post_as(&st, uri, &alice, b"").await;
    assert!(!s.is_success(), "atomic={atomic} foreign={foreign}: the birth must be refused at the call, got {s} {b}");
    assert!(b.contains("connector-birth-ungoverned"), "atomic={atomic} foreign={foreign}: {b}");
    assert_eq!(
        get_as(&st, "/v1/ws/1/connectors/c1", &alice).await.0,
        StatusCode::NOT_FOUND,
        "nothing was created"
    );
}

#[tokio::test]
async fn issue_327_guest_bound_set_create_is_refused_at_the_call() {
    birth_327(false, false).await;
    birth_327(true, false).await;
}

#[tokio::test]
async fn issue_327_guest_set_at_create_is_refused_at_the_call() {
    birth_327(false, true).await;
    birth_327(true, true).await;
}

// =========================================================================
// restact#408 / ADR-0120 D2 -- SSE framing is total over event names
// =========================================================================

/// Names the framing layer must never hand to axum: axum's `Event::event` asserts
/// there is no CR or LF and panics, which drops the stream.
const BAD_FRAME_NAMES_408: &[&str] = &["x\ny", "x\ry", "x\r\ny", "\n"];

/// After the poisoned event the stream must still deliver `marker`, then stay open
/// (a timeout, not end-of-stream).
async fn assert_delivers_then_stays_open_408(stream: &mut axum::body::BodyDataStream, marker: &str, what: &str) {
    use tokio_stream::StreamExt;
    let mut text = String::new();
    let deadline = tokio::time::Instant::now() + SSE_WAIT;
    while !text.contains(marker) {
        match tokio::time::timeout_at(deadline, stream.next()).await {
            Ok(Some(Ok(chunk))) => text.push_str(&String::from_utf8_lossy(&chunk)),
            Ok(Some(Err(e))) => panic!("{what}: stream errored: {e}"),
            Ok(None) => panic!("{what}: stream ended before '{marker}' arrived: {text:?}"),
            Err(_) => break,
        }
    }
    assert!(text.contains(marker), "{what}: the valid event after a bad-named one must arrive: {text:?}");
    assert!(
        !text.contains("x\ny") && !text.contains("event: x"),
        "{what}: a frame with a CR/LF name must be skipped, never emitted: {text:?}"
    );
    match tokio::time::timeout(std::time::Duration::from_millis(300), stream.next()).await {
        Err(_) => {}
        Ok(None) => panic!("{what}: the stream closed after the valid event; it must stay open"),
        Ok(Some(_)) => {}
    }
}

/// The replay-ring scenario: a bad-named event already retained on the topic must not
/// kill a fresh subscriber, nor the reconnect after it; the following good event
/// still arrives and the stream stays open.
#[tokio::test]
async fn sse_replay_of_a_crlf_named_event_is_skipped_and_the_stream_survives() {
    for bad in BAD_FRAME_NAMES_408 {
        let st = fresh_state();
        assert_eq!(
            send(&st, put_json("/v1/room/408", br#"{"k":"v"}"#)).await.0,
            StatusCode::NO_CONTENT
        );
        st.event_bus.publish("room/408", bad, "{\"n\":1}");
        st.event_bus.publish("room/408", "good-event", "{\"n\":2}");
        for round in 0..2 {
            let resp = router(&st)
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri("/v1/room/408")
                        .header(header::ACCEPT, "text/event-stream")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let mut stream = resp.into_body().into_data_stream();
            assert_delivers_then_stays_open_408(&mut stream, "good-event", &format!("exact replay {bad:?} round {round}")).await;
        }
    }
}

/// Live delivery (no replay): the subscriber is already attached when the bad-named
/// event is fanned out.
#[tokio::test]
async fn sse_live_crlf_named_event_is_skipped_and_the_stream_survives() {
    let st = fresh_state();
    assert_eq!(
        send(&st, put_json("/v1/room/408live", br#"{"k":"v"}"#)).await.0,
        StatusCode::NO_CONTENT
    );
    let resp = router(&st)
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/room/408live")
                .header(header::ACCEPT, "text/event-stream")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let mut stream = resp.into_body().into_data_stream();
    st.event_bus.publish("room/408live", "x\ny", "{}");
    st.event_bus.publish("room/408live", "good-event", "{}");
    assert_delivers_then_stays_open_408(&mut stream, "good-event", "exact live").await;
}

/// Subtree streams (ADR-0083) frame through `event_to_sse_no_id`: a descendant's
/// bad-named event must be skipped there too.
#[tokio::test]
async fn subtree_stream_skips_a_crlf_named_descendant_event_and_survives() {
    let st = auth_state_inherit();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    assert_eq!(
        put_json_as(
            &st,
            "/v1/ws408",
            &alice,
            br#"{"$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}"#
        )
        .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        put_json_as(&st, "/v1/ws408/pages/p1", &alice, br#"{"body":"hi"}"#).await,
        StatusCode::NO_CONTENT
    );
    let (status, mut stream) = open_sse(&st, "ws408", &alice, /* subtree = */ true).await;
    assert_eq!(status, StatusCode::OK);
    st.event_bus.publish(
        "ws408/pages/p1",
        "x\ny",
        r#"{"event":"onChange","object":"ws408/pages/p1","subject":"alice"}"#,
    );
    st.event_bus.publish(
        "ws408/pages/p1",
        "onChange",
        r#"{"event":"onChange","object":"ws408/pages/p1","subject":"alice","marker":"good-event"}"#,
    );
    assert_delivers_then_stays_open_408(&mut stream, "good-event", "subtree live").await;
}

// =========================================================================
// restact#408 / ADR-0120 D2 -- native publish refuses a malformed event name
// =========================================================================

fn native_publish_probe_408() -> WasmtimeExecutor {
    let store: Arc<dyn crate::store::Store> = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("build");
    // Publishes `{"name": ...}` (a JSON string) on topic `room/408n`; answers the
    // error code, or "ok".
    let handler: crate::wasm_exec::NativeHandler =
        std::sync::Arc::new(|ctx: &mut crate::wasm_exec::NativeCtx| {
            let name: String = serde_json::from_slice(ctx.input()).unwrap_or_default();
            let code = match ctx.publish("room/408n", &name, "{}") {
                Ok(()) => "ok".to_string(),
                Err(e) => e.code,
            };
            Ok(code.into_bytes())
        });
    let mut spec = crate::wasm_exec::NativeVerbSpec::new(
        crate::wasm_exec::VerbKind::Action,
        crate::policy::Policy::default_for("anonymous"),
    );
    spec.granted_event = true;
    exec.register_native_verb(":pub408", spec, handler);
    exec
}

fn native_publish_code_408(exec: &WasmtimeExecutor, name: &str) -> String {
    let out = exec
        .invoke(
            ":pub408",
            Some(crate::wasm_exec::VerbKind::Action),
            &crate::auth::Principal::anonymous(),
            serde_json::to_vec(name).unwrap(),
        )
        .expect("native invoke ok");
    String::from_utf8(out).unwrap()
}

#[test]
fn native_publish_accepts_a_well_formed_event_name() {
    let exec = native_publish_probe_408();
    assert_eq!(native_publish_code_408(&exec, "ok-name"), "ok");
    assert_eq!(native_publish_code_408(&exec, &"a".repeat(128)), "ok", "128 bytes is the maximum");
    assert_eq!(native_publish_code_408(&exec, "a\u{85}b"), "ok", "C1 controls are not refused");
}

#[test]
fn native_publish_refuses_a_malformed_event_name_with_invalid_input() {
    let exec = native_publish_probe_408();
    // Positive control first: the probe itself reaches the publish path.
    assert_eq!(native_publish_code_408(&exec, "ok-name"), "ok");
    for (label, bad) in [
        ("LF", "x\ny".to_string()),
        ("CR", "x\ry".to_string()),
        ("CRLF", "x\r\ny".to_string()),
        ("empty", String::new()),
        ("129 bytes", "a".repeat(129)),
        ("NUL", "\u{0}".to_string()),
        ("ESC", "a\u{1b}b".to_string()),
        ("DEL", "a\u{7f}b".to_string()),
    ] {
        assert_eq!(
            native_publish_code_408(&exec, &bad),
            "invalid-input",
            "native publish of a {label} event name must be refused"
        );
    }
}

/// Defence in depth: whatever the publish path does with a bad name, nothing
/// malformed may reach the bus ring (which the replay path re-serves on reconnect).
#[test]
fn native_publish_of_a_malformed_name_leaves_nothing_on_the_bus() {
    let exec = native_publish_probe_408();
    let _ = native_publish_code_408(&exec, "x\ny");
    let _ = native_publish_code_408(&exec, "ok-name");
    let (ring, _rx) = exec.event_bus().subscribe("room/408n", 0);
    let names: Vec<&str> = ring.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, vec!["ok-name"], "only the well-formed event is retained");
}

// ======================================================================
// restact#407 (= #295 M10) + #295 M1/M3/M7/M9 over HTTP, JS verbs, both consistency
// modes: an inherited value is gated at the HOLDING ancestor (ADR-0112 amendment),
// never at the inheriting child. RED tests say so in their doc comment.
// ======================================================================

const HB407_PROPS: &str = r#"[{"name":"sec","inherit":true,"acl":{"read":["owner"],"write":["owner"]}},{"name":"pub","inherit":true,"acl":{"read":["public"],"write":["owner"]}}]"#;
const HB407_NOOP: &str = r#"function invoke(i){ return "decl"; }"#;

/// Alice owns holder `ih` (`sec` owner-only, `pub` public) and the probe `ih/{id}:rd`.
async fn hb_407_setup(st: &Arc<AppState>, alice: &str) {
    hb_c1_deploy(st, alice, "ih:decl", HB407_NOOP, HB407_PROPS).await;
    assert_eq!(
        put_json_as(st, "/v1/ih", alice, br#"{"sec":"S3CRET","pub":"OPEN"}"#).await,
        StatusCode::NO_CONTENT
    );
    hb_c1_deploy(
        st,
        alice,
        "ih/{id}:rd",
        r#"function invoke(i){ return String(obj.get("sec"))+"|"+String(obj.get("pub")); }"#,
        HB407_PROPS,
    )
    .await;
}

/// RED on 758ce3b, both modes: bob is only the pending creator of `ih/7`, yet the
/// snapshot seeds alice's `read:[owner]` `sec` where he counts as the owner.
async fn hb_407_bound_get_absent_child(atomic: bool) {
    let Some(st) = hb_c1_state(atomic) else { return };
    let (alice, bob) = (tok("alice"), tok("bob"));
    hb_407_setup(&st, &alice).await;
    let (s, b) = post_as(&st, "/v1/ih/7:rd", &bob, b"").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b.contains("OPEN"), "vacuity: the public inherited value reads: {b}");
    assert!(!b.contains("S3CRET"), "bob must not read alice's owner-only value: {b}");
    let (s, b) = post_as(&st, "/v1/ih/7:rd", &alice, b"").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b.contains("S3CRET"), "alice reads her own value: {b}");
}

#[tokio::test]
async fn hb_407_bound_get_absent_child_conditional() {
    hb_407_bound_get_absent_child(false).await;
}

#[tokio::test]
async fn hb_407_bound_get_absent_child_atomic_invocation() {
    hb_407_bound_get_absent_child(true).await;
}

/// RED on 758ce3b: bob owns the child `ih/8`, so `read:[owner]` evaluated against it
/// admits him to the holder's value.
#[tokio::test]
async fn s407_js_data_plane_child_owned() {
    let Some(st) = hb_c1_state(false) else { return };
    let (alice, bob) = (tok("alice"), tok("bob"));
    hb_407_setup(&st, &alice).await;
    assert_eq!(put_json_as(&st, "/v1/ih/8", &bob, br#"{"x":"1"}"#).await, StatusCode::NO_CONTENT);
    let (s, b) = get_as(&st, "/v1/ih/8", &bob).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b.contains("OPEN"), "vacuity: {b}");
    assert!(!b.contains("S3CRET"), "owning the child must not unlock the holder's value: {b}");
    let (_, b) = get_as(&st, "/v1/ih/8", &alice).await;
    assert!(b.contains("S3CRET"), "alice reads it through bob's child (never more than her read of ih): {b}");
}

/// RED on 758ce3b in BOTH modes: `set-at` creates `ih/9` as bob, then `get-at` evaluates
/// the ACL against that new child. (Conditional: the set-at commits first. Atomic: the
/// foreign buffer is `pending_create`.)
async fn hb_407_foreign_get_at_new_child(atomic: bool) {
    let Some(st) = hb_c1_state(atomic) else { return };
    let (alice, bob) = (tok("alice"), tok("bob"));
    hb_407_setup(&st, &alice).await;
    hb_c1_deploy(
        &st,
        &alice,
        "ihx:go",
        r#"function invoke(i){ obj.setAt("ih/9","x","1"); return String(obj.getAt("ih/9","sec")); }"#,
        "[]",
    )
    .await;
    let (s, b) = post_as(&st, "/v1/ihx:go", &bob, b"ih/9").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(!b.contains("S3CRET"), "a child bob just created must not unlock the holder: {b}");
}

#[tokio::test]
async fn hb_407_foreign_get_at_new_child_conditional() {
    hb_407_foreign_get_at_new_child(false).await;
}

#[tokio::test]
async fn hb_407_foreign_get_at_new_child_atomic_invocation() {
    hb_407_foreign_get_at_new_child(true).await;
}

/// RED on 758ce3b (#407 on the `set-at-if` compare path, NOT #295 M3c): bob owns
/// `ih/8`, and the compare sees the holder's `sec`, so a guess matches. Conditional
/// only: the atomic level refuses `setAtIf`.
#[tokio::test]
async fn s407_js_set_at_if_is_no_oracle() {
    let Some(st) = hb_c1_state(false) else { return };
    let (alice, bob) = (tok("alice"), tok("bob"));
    hb_407_setup(&st, &alice).await;
    assert_eq!(put_json_as(&st, "/v1/ih/8", &bob, br#"{"x":"1"}"#).await, StatusCode::NO_CONTENT);
    hb_c1_deploy(
        &st,
        &bob,
        "ih/8:guess",
        r#"function invoke(i){ try { obj.setAtIf("ih/8","sec","v","S3CRET"); return "matched"; } catch(e){ return "refused:"+String(e&&e.message); } }"#,
        "[]",
    )
    .await;
    let (s, b) = post_as(&st, "/v1/ih/8:guess", &bob, b"").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b.contains("refused:"), "the intercept must fire, with a refusal: {b}");
    assert!(!b.contains("matched"), "the compare observed the holder's value: {b}");
    hb_c1_deploy(
        &st,
        &bob,
        "ih/8:absent",
        r#"function invoke(i){ try { obj.setAtIf("ih/8","sec","v",undefined); return "matched"; } catch(e){ return "refused:"+String(e&&e.message); } }"#,
        "[]",
    )
    .await;
    let (s, b) = post_as(&st, "/v1/ih/8:absent", &bob, b"").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b.contains("matched"), "expecting absent matches what bob sees: {b}");
}

/// RED on 758ce3b (#295 M1a): the seeded 700 KB holder value counts toward the child's
/// size cap, so a 400 KB own write is refused. Each value alone is under 1 MiB; the sum
/// is over.
async fn hb_407_m1a(atomic: bool) {
    let Some(st) = hb_c1_state(atomic) else { return };
    let alice = tok("alice");
    let blob = r#"{"name":"blob","inherit":true,"acl":{"read":["public"],"write":["owner"]}}"#;
    hb_c1_deploy(&st, &alice, "big:decl", HB407_NOOP, &format!("[{blob}]")).await;
    let body = format!(r#"{{"blob":"{}"}}"#, "z".repeat(700_000));
    assert_eq!(put_json_as(&st, "/v1/big", &alice, body.as_bytes()).await, StatusCode::NO_CONTENT);
    hb_c1_deploy(
        &st,
        &alice,
        "big/{id}:fill",
        r#"function invoke(i){ obj.set("mine","y".repeat(400000)); return "ok"; }"#,
        &format!(r#"[{blob},{{"name":"mine"}}]"#),
    )
    .await;
    let (s, b) = post_as(&st, "/v1/big/1:fill", &alice, b"").await;
    assert_eq!(s, StatusCode::OK, "an inherited value is not the child's state: {}", &b[..b.len().min(300)]);
    assert!(b.contains("ok"), "{}", &b[..b.len().min(300)]);
}

#[tokio::test]
async fn hb_407_m1a_inherited_values_do_not_count_toward_the_size_cap_conditional() {
    hb_407_m1a(false).await;
}

#[tokio::test]
async fn hb_407_m1a_inherited_values_do_not_count_toward_the_size_cap_atomic_invocation() {
    hb_407_m1a(true).await;
}

/// RED on 758ce3b (#295 M1b): the call-time cap ignores the `$owner` the creating write
/// stamps, so the 1024th key is admitted and the commit then overshoots.
async fn hb_407_m1b(atomic: bool) {
    let Some(st) = hb_c1_state(atomic) else { return };
    let alice = tok("alice");
    hb_c1_deploy(
        &st,
        &alice,
        "cap/{id}:fill",
        r#"function invoke(i){ var n=0; try { for(;n<1024;n++){ obj.set("k"+n,"v"); } } catch(e){ return "failed at "+n; } return "all"; }"#,
        "[]",
    )
    .await;
    let (s, b) = post_as(&st, "/v1/cap/1:fill", &alice, b"").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b.contains("failed at 1023"), "the stamped $owner takes the 1024th key: {b}");
    let (s, d) = get_as(&st, "/v1/cap/1", &alice).await;
    assert_eq!(s, StatusCode::OK, "{d}");
    let v: serde_json::Value = serde_json::from_str(&d).expect("json");
    assert_eq!(v.as_object().map(|m| m.len()), Some(1023), "{}", &d[..d.len().min(200)]);
}

#[tokio::test]
async fn hb_407_m1b_call_time_cap_counts_the_stamped_owner_conditional() {
    hb_407_m1b(false).await;
}

#[tokio::test]
async fn hb_407_m1b_call_time_cap_counts_the_stamped_owner_atomic_invocation() {
    hb_407_m1b(true).await;
}

/// PIN (#295 M1b, foreign path): a FOREIGN `set-at` that creates the object also
/// stamps `$owner` at commit, so the call-time cap must count it. Without the count the
/// 1024th key succeeds at the call and the whole write set is then discarded at commit.
/// Mutation check: removing the `$owner` count in `buffer_foreign_set` turns the atomic
/// leg RED.
async fn hb_407_m1b_foreign(atomic: bool) {
    let Some(st) = hb_c1_state(atomic) else { return };
    let alice = tok("alice");
    hb_c1_deploy(
        &st,
        &alice,
        "fcap/{id}:fill",
        r#"function invoke(i){ var n=0; try { for(;n<1024;n++){ obj.setAt("fcapt/1","k"+n,"v"); } } catch(e){ return "failed at "+n; } return "all"; }"#,
        "[]",
    )
    .await;
    let (s, b) = post_as(&st, "/v1/fcap/1:fill", &alice, b"").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b.contains("failed at 1023"), "the stamped $owner takes the 1024th key at the call: {b}");
    let (s, d) = get_as(&st, "/v1/fcapt/1", &alice).await;
    assert_eq!(s, StatusCode::OK, "the 1023 admitted writes commit: {d}");
    let v: serde_json::Value = serde_json::from_str(&d).expect("json");
    assert_eq!(v.as_object().map(|m| m.len()), Some(1023), "{}", &d[..d.len().min(200)]);
}

#[tokio::test]
async fn hb_407_m1b_foreign_create_cap_counts_the_stamped_owner_conditional() {
    hb_407_m1b_foreign(false).await;
}

#[tokio::test]
async fn hb_407_m1b_foreign_create_cap_counts_the_stamped_owner_atomic_invocation() {
    hb_407_m1b_foreign(true).await;
}

/// PIN (#295 M3b, F1): a bound `get` reads as the OBJECT's owner, not the declaring
/// verb's. Carol declares `pub` (`read:[owner]`, `write:[public]`) but alice owns `f1b/1`.
async fn hb_407_m3b(atomic: bool) {
    let Some(st) = hb_c1_state(atomic) else { return };
    let (alice, carol) = (tok("alice"), tok("carol"));
    hb_c1_deploy(
        &st,
        &carol,
        "f1b/{id}:rd",
        r#"function invoke(i){ return String(obj.get("pub")); }"#,
        r#"[{"name":"pub","acl":{"read":["owner"],"write":["public"]}}]"#,
    )
    .await;
    assert_eq!(put_json_as(&st, "/v1/f1b/1", &alice, br#"{"pub":"hidden"}"#).await, StatusCode::NO_CONTENT);
    let (s, b) = post_as(&st, "/v1/f1b/1:rd", &alice, b"").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b.contains("hidden"), "the object's owner reads it: {b}");
    let (s, b) = post_as(&st, "/v1/f1b/1:rd", &carol, b"").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(!b.contains("hidden"), "the declaring verb's owner is not the object's owner: {b}");
}

#[tokio::test]
async fn hb_407_m3b_f1_bound_get_reads_as_the_objects_owner_conditional() {
    hb_407_m3b(false).await;
}

#[tokio::test]
async fn hb_407_m3b_f1_bound_get_reads_as_the_objects_owner_atomic_invocation() {
    hb_407_m3b(true).await;
}

/// PIN (#295 M9): the atomic foreign buffer reads a pending create back through
/// `get-at` for an `owner`-read declared member.
#[tokio::test]
async fn c1_atomic_foreign_get_at_reads_back_a_pending_create() {
    let Some(st) = hb_c1_state(true) else { return };
    let (alice, bob) = (tok("alice"), tok("bob"));
    hb_c1_deploy(
        &st,
        &alice,
        "pg/{id}:decl",
        HB407_NOOP,
        r#"[{"name":"s","acl":{"read":["owner"],"write":["owner"]}}]"#,
    )
    .await;
    hb_c1_deploy(
        &st,
        &alice,
        "pgo:go",
        r#"function invoke(i){ obj.setAt("pg/1","s","mine"); return String(obj.getAt("pg/1","s")); }"#,
        "[]",
    )
    .await;
    let (s, b) = post_as(&st, "/v1/pgo:go", &bob, b"").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b.contains("mine"), "{b}");
}

/// RED on 758ce3b, both modes (HTTP twin of unit A14 (a)+(b)): `prop:blocked` in bob's
/// own declaration at `po/c` must not match against the child's `blocked=bob`, nor
/// against a holder member bob cannot read. Each plane's body is byte-identical across
/// the `blocked=bob` and `blocked=carol` runs and never shows `OPEN`.
async fn hb_407_prop_oracle_run(atomic: bool, blocked: &str) -> (String, String) {
    let Some(st) = hb_c1_state(atomic) else { return (String::new(), String::new()) };
    let (alice, bob) = (tok("alice"), tok("bob"));
    hb_c1_deploy(
        &st,
        &alice,
        "po:decl",
        HB407_NOOP,
        r#"[{"name":"pub","inherit":true,"acl":{"read":["public"],"write":["owner"]}},{"name":"blocked","acl":{"read":["owner"],"write":["owner"]}}]"#,
    )
    .await;
    let body = format!(r#"{{"pub":"OPEN","blocked":"{blocked}"}}"#);
    assert_eq!(put_json_as(&st, "/v1/po", &alice, body.as_bytes()).await, StatusCode::NO_CONTENT);
    assert_eq!(
        put_json_as(&st, "/v1/po/c", &bob, br#"{"x":"1","blocked":"bob"}"#).await,
        StatusCode::NO_CONTENT
    );
    hb_c1_deploy(
        &st,
        &bob,
        "po/c:steal",
        r#"function invoke(i){ return String(obj.get("pub")); }"#,
        r#"[{"name":"pub","inherit":true,"acl":{"read":["prop:blocked"],"write":["owner"]}}]"#,
    )
    .await;
    let (s, data) = get_as(&st, "/v1/po/c", &bob).await;
    assert_eq!(s, StatusCode::OK, "{data}");
    assert!(data.contains(r#""x":"1""#), "vacuity: the child reads: {data}");
    let (s, verb) = post_as(&st, "/v1/po/c:steal", &bob, b"").await;
    assert_eq!(s, StatusCode::OK, "{verb}");
    (data, verb)
}

async fn hb_407_prop_oracle(atomic: bool) {
    if hb_c1_state(atomic).is_none() {
        return;
    }
    let (d1, v1) = hb_407_prop_oracle_run(atomic, "bob").await;
    let (d2, v2) = hb_407_prop_oracle_run(atomic, "carol").await;
    assert!(!d1.contains("OPEN") && !d2.contains("OPEN"), "data plane showed pub: {d1} / {d2}");
    assert!(!v1.contains("OPEN") && !v2.contains("OPEN"), "verb plane showed pub: {v1} / {v2}");
    assert_eq!(d1, d2, "data plane differs with a member bob cannot read");
    assert_eq!(v1, v2, "verb plane differs with a member bob cannot read");
}

#[tokio::test]
async fn hb_407_prop_oracle_is_closed_on_both_planes_conditional() {
    hb_407_prop_oracle(false).await;
}

#[tokio::test]
async fn hb_407_prop_oracle_is_closed_on_both_planes_atomic_invocation() {
    hb_407_prop_oracle(true).await;
}

/// PIN (#295 M3c): a declared `write:[public]` does not widen the object's own write
/// policy through `set-at-if`. The expected value is what bob reads, so the CAS passes
/// and the write gate decides. Conditional only: the atomic level refuses `setAtIf`.
/// Mutation check: skip `check_object_write` for a `Cas` precondition and see it RED.
#[tokio::test]
async fn hb_m295_m3c_js_set_at_if_does_not_widen() {
    let Some(st) = hb_c1_state(false) else { return };
    let (alice, bob) = (tok("alice"), tok("bob"));
    hb_c1_deploy(
        &st,
        &alice,
        "nw/{id}:cas",
        r#"function invoke(i){ try { obj.setAtIf("nw/1","pub","x",obj.getAt("nw/1","pub")); return "wrote"; } catch(e){ return "refused:"+String(e&&e.message); } }"#,
        r#"[{"name":"pub","acl":{"read":["public"],"write":["public"]}}]"#,
    )
    .await;
    assert_eq!(put_json_as(&st, "/v1/nw/1", &alice, br#"{"pub":"orig"}"#).await, StatusCode::NO_CONTENT);
    let (s, b) = post_as(&st, "/v1/nw/1:cas", &bob, b"").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b.contains("refused:"), "bob is refused: {b}");
    assert!(b.to_lowercase().contains("forbidden"), "with the forbidden code: {b}");
    let (_, d) = get_as(&st, "/v1/nw/1", &alice).await;
    assert!(d.contains("orig") && !d.contains("\"x\""), "the value is untouched: {d}");
}

// ======================================================================
// Object-data parity (restact#448, #418, #451, #449): a verb's `object`
// capability sees the same data and enforces the same rules as the data plane
// and as its own commit. JS verbs over HTTP, both consistency modes.
// ======================================================================

/// GET with a bearer token, headers returned (the read-set header is the point).
async fn n2_get_headers_as(st: &Arc<AppState>, uri: &str, token: &str) -> (StatusCode, HeaderMap, String) {
    let req = Request::builder()
        .method("GET")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let (s, h, b) = send(st, req).await;
    (s, h, String::from_utf8_lossy(&b).to_string())
}

// ---- #448: the call-time `prop:` check agrees with the commit ----------------

/// `editor` is publicly writable; `doc` is writable only by the subject its `editor`
/// member names, as stored before the write. `dd/1` is open for write at the object
/// level and `editor` is alice's, so bob may set `editor` but not `doc`.
const N2_448_PROPS: &str = r#"[{"name":"editor","acl":{"read":["public"],"write":["public"]}},{"name":"doc","acl":{"read":["public"],"write":["prop:editor"]}}]"#;

async fn n2_448_setup(st: &Arc<AppState>, alice: &str, obj: &str) {
    // Two PUTs: `doc` is gated by the STORED `editor`, so it cannot ride the creating write.
    assert_eq!(
        put_json_as(
            st,
            &format!("/v1/{obj}"),
            alice,
            br#"{"editor":"alice","$policy":{"read":["public"],"write":["public"],"delete":["owner"]}}"#,
        )
        .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(put_json_as(st, &format!("/v1/{obj}"), alice, br#"{"doc":"orig"}"#).await, StatusCode::NO_CONTENT);
}

/// Bound `set` of `editor` then `doc`: the guest must be refused on `doc` at the call
/// (the data plane refuses the same two members in one PUT), and `doc` must not land.
async fn n2_448_bound(atomic: bool) {
    let Some(st) = hb_c1_state(atomic) else { return };
    let (alice, bob) = (tok("alice"), tok("bob"));
    hb_c1_deploy(&st, &alice, "dd:decl", r#"function invoke(i){ return "d"; }"#, N2_448_PROPS).await;
    n2_448_setup(&st, &alice, "dd/1").await;
    hb_c1_deploy(
        &st,
        &alice,
        "dd/{id}:two",
        r#"function invoke(i){
             var out = [];
             try { obj.set("editor","bob"); out.push("editor:ok"); } catch(e){ out.push("editor:refused"); }
             try { obj.set("doc","x"); out.push("doc:ok"); } catch(e){ out.push("doc:refused"); }
             return out.join(",");
           }"#,
        N2_448_PROPS,
    )
    .await;
    // The data plane's verdict for the same two members in one PUT (the rule to match).
    assert_eq!(
        put_json_as(&st, "/v1/dd/2", &alice, br#"{"editor":"alice","$policy":{"write":["public"]}}"#).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        put_json_as(&st, "/v1/dd/2", &bob, br#"{"editor":"bob","doc":"x"}"#).await,
        StatusCode::FORBIDDEN,
        "vacuity: the data plane refuses editor+doc in one PUT"
    );

    let (s, b) = post_as(&st, "/v1/dd/1:two", &bob, b"").await;
    assert_eq!(s, StatusCode::OK, "atomic={atomic}: {b}");
    assert!(b.contains("editor:ok"), "atomic={atomic}: bob may set editor: {b}");
    assert!(
        b.contains("doc:refused"),
        "atomic={atomic}: the guest was told a write succeeded that the commit drops: {b}"
    );
    let (_, d) = get_as(&st, "/v1/dd/1", &alice).await;
    assert!(d.contains("\"doc\":\"orig\""), "atomic={atomic}: doc must not have landed: {d}");

    // Reverse case: alice is the stored editor, so setting editor=bob then doc is admitted
    // at the call and at the commit, and both land.
    hb_c1_deploy(
        &st,
        &alice,
        "dd/{id}:rev",
        r#"function invoke(i){
             var out = [];
             try { obj.set("editor","bob"); out.push("editor:ok"); } catch(e){ out.push("editor:refused"); }
             try { obj.set("doc","x"); out.push("doc:ok"); } catch(e){ out.push("doc:refused"); }
             return out.join(",");
           }"#,
        "[]",
    )
    .await;
    n2_448_setup(&st, &alice, "dd/4").await;
    let (s, b) = post_as(&st, "/v1/dd/4:rev", &alice, b"").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b.contains("editor:ok") && b.contains("doc:ok"), "atomic={atomic}: the stored editor writes both: {b}");
    let (_, d) = get_as(&st, "/v1/dd/4", &alice).await;
    assert!(d.contains("\"editor\":\"bob\"") && d.contains("\"doc\":\"x\""), "atomic={atomic}: both landed: {d}");

    // Control: alice, the stored editor, may set doc, and it lands.
    hb_c1_deploy(
        &st,
        &alice,
        "dd/{id}:solo",
        r#"function invoke(i){ try { obj.set("doc","by-alice"); return "doc:ok"; } catch(e){ return "doc:refused"; } }"#,
        "[]",
    )
    .await;
    assert_eq!(
        put_json_as(&st, "/v1/dd/3", &alice, br#"{"editor":"alice","$policy":{"write":["public"]}}"#).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(put_json_as(&st, "/v1/dd/3", &alice, br#"{"doc":"orig"}"#).await, StatusCode::NO_CONTENT);
    let (s, b) = post_as(&st, "/v1/dd/3:solo", &alice, b"").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b.contains("doc:ok"), "control: the stored editor writes doc: {b}");
    let (_, d) = get_as(&st, "/v1/dd/3", &alice).await;
    assert!(d.contains("by-alice"), "control: the write landed: {d}");
}

#[tokio::test]
async fn n2_448_bound_set_call_time_prop_check_ignores_the_invocations_own_writes_conditional() {
    n2_448_bound(false).await;
}

#[tokio::test]
async fn n2_448_bound_set_call_time_prop_check_ignores_the_invocations_own_writes_atomic() {
    n2_448_bound(true).await;
}

/// The atomic foreign `set-at` buffer has the same two views: `editor` then `doc` on
/// a FOREIGN object. (Conditional mode commits each `set-at` at once, so the second
/// legitimately sees the first, like two separate requests; only atomic buffers.)
#[tokio::test]
async fn n2_448_atomic_foreign_set_at_call_time_prop_check_ignores_the_invocations_own_writes() {
    let Some(st) = hb_c1_state(true) else { return };
    let (alice, bob) = (tok("alice"), tok("bob"));
    hb_c1_deploy(&st, &alice, "dd:decl", r#"function invoke(i){ return "d"; }"#, N2_448_PROPS).await;
    n2_448_setup(&st, &alice, "dd/5").await;
    hb_c1_deploy(
        &st,
        &alice,
        "ddx:go",
        r#"function invoke(i){
             var out = [];
             try { obj.setAt("dd/5","editor","bob"); out.push("editor:ok"); } catch(e){ out.push("editor:refused"); }
             try { obj.setAt("dd/5","doc","x"); out.push("doc:ok"); } catch(e){ out.push("doc:refused"); }
             return out.join(",");
           }"#,
        "[]",
    )
    .await;
    let (s, b) = post_as(&st, "/v1/ddx:go", &bob, b"").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b.contains("editor:ok"), "{b}");
    assert!(b.contains("doc:refused"), "the buffered foreign set-at told the guest a dropped write succeeded: {b}");
    let (_, d) = get_as(&st, "/v1/dd/5", &alice).await;
    assert!(d.contains("\"doc\":\"orig\""), "doc must not have landed: {d}");
}

// ---- #418: an existing ownerless object is never a creation ------------------

fn n2_birth_state(atomic: bool, store: Arc<MemStore>) -> Option<Arc<AppState>> {
    if !artifact(JS_RUNNER).exists() {
        require_js_or_skip("js-runner unavailable");
        return None;
    }
    let mut exec = WasmtimeExecutor::new(store).expect("exec");
    exec.set_atomic_invocation(atomic);
    exec.set_egress_connector_prefix(Some("ws/{ws}/connectors".to_string()));
    let st = mk_state(Arc::new(exec), Some(TEST_SECRET.to_vec()), Default::default());
    crate::bootstrap::bootstrap_js_runner(&st, artifact(JS_RUNNER).to_str().unwrap());
    Some(st)
}

async fn n2_418(atomic: bool) {
    let store = Arc::new(MemStore::new());
    // An EXISTING object under the connector prefix with data but no `$owner`.
    let mut legacy = std::collections::BTreeMap::new();
    legacy.insert("note".to_string(), "legacy".to_string());
    crate::store::Store::put_attrs(store.as_ref(), "ws/1/connectors/old", &legacy).expect("seed");
    let Some(st) = n2_birth_state(atomic, store) else { return };
    let alice = tok("alice");
    hb_c1_deploy(
        &st,
        &alice,
        "ws/{w}/connectors/{id}:go",
        r#"function invoke(i){ try { obj.set("k","v"); return "ok"; } catch(e){ return "refused:"+String(e&&e.message); } }"#,
        r#"[{"name":"k","acl":{"read":["public"],"write":["public"]}}]"#,
    )
    .await;
    // The rule: a birth is an ABSENT object. The data plane admits this write ...
    let (s, b) = put_json_body(&st, "/v1/ws/1/connectors/old", &alice, br#"{"note":"legacy","k":"v0"}"#).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "atomic={atomic}: the data plane admits the write: {b}");
    assert!(
        !b.contains("connector-birth-ungoverned"),
        "atomic={atomic}: the data plane must not treat an existing object as a birth: {s} {b}"
    );
    // ... so the verb's bound set must reach the same verdict.
    let (s, b) = post_as(&st, "/v1/ws/1/connectors/old:go", &alice, b"").await;
    assert_eq!(s, StatusCode::OK, "atomic={atomic}: {b}");
    assert!(
        !b.contains("connector-birth-ungoverned") && !b.contains("refused"),
        "atomic={atomic}: a verb's bound set on an existing ownerless object is not a birth: {b}"
    );
    let (_, d) = get_as(&st, "/v1/ws/1/connectors/old", &alice).await;
    assert!(d.contains("\"k\":\"v\""), "atomic={atomic}: the verb's write landed: {d}");
    // The birth rule itself still fires for a truly absent object (the intercept is live).
    let (s, b) = post_as(&st, "/v1/ws/1/connectors/fresh:go", &alice, b"").await;
    assert!(
        !s.is_success() || b.contains("refused"),
        "atomic={atomic}: a genuine creation under the prefix stays refused: {s} {b}"
    );
    assert!(b.contains("connector-birth-ungoverned"), "atomic={atomic}: {b}");
}

#[tokio::test]
async fn n2_418_existing_ownerless_object_is_not_a_connector_birth_conditional() {
    n2_418(false).await;
}

#[tokio::test]
async fn n2_418_existing_ownerless_object_is_not_a_connector_birth_atomic() {
    n2_418(true).await;
}

// ---- #451: a bound get inherits a member only ANOTHER verb declares ----------

const N2_451_PROPS: &str = r#"[{"name":"sec","inherit":true,"acl":{"read":["owner"],"write":["owner"]}},{"name":"pub","inherit":true,"acl":{"read":["public"],"write":["owner"]}}]"#;

async fn n2_451(atomic: bool) {
    let Some(st) = hb_c1_state(atomic) else { return };
    let (alice, bob) = (tok("alice"), tok("bob"));
    // Alice owns the holder `ih` and the verb that declares both members `inherit`.
    hb_c1_deploy(&st, &alice, "ih:decl", r#"function invoke(i){ return "d"; }"#, N2_451_PROPS).await;
    assert_eq!(
        put_json_as(&st, "/v1/ih", &alice, br#"{"sec":"S3CRET","pub":"OPEN"}"#).await,
        StatusCode::NO_CONTENT
    );
    // The reader declares neither member; they are declared only by `ih:decl`.
    hb_c1_deploy(
        &st,
        &alice,
        "ih/{id}:rd",
        r#"function invoke(i){ return String(obj.get("sec"))+"|"+String(obj.get("pub")); }"#,
        r#"[{"name":"unrelated"}]"#,
    )
    .await;
    // An existing child with data of its own.
    assert_eq!(put_json_as(&st, "/v1/ih/7", &alice, br#"{"x":"1"}"#).await, StatusCode::NO_CONTENT);
    // The data plane resolves inheritance registry-wide (the rule to match).
    let (_, d) = get_as(&st, "/v1/ih/7", &bob).await;
    assert!(d.contains("OPEN"), "vacuity: GET /v1/ih/7 shows the inherited public value: {d}");

    for child in ["ih/7"] {
        let (s, b) = post_as(&st, &format!("/v1/{child}:rd"), &bob, b"").await;
        assert_eq!(s, StatusCode::OK, "atomic={atomic} {child}: {b}");
        assert!(
            b.contains("OPEN"),
            "atomic={atomic} {child}: the capability must inherit what the data plane inherits: {b}"
        );
        assert!(
            !b.contains("S3CRET"),
            "atomic={atomic} {child}: the holder gate still applies to the owner-only member: {b}"
        );
    }
    let (s, b) = post_as(&st, "/v1/ih/7:rd", &alice, b"").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b.contains("S3CRET") && b.contains("OPEN"), "atomic={atomic}: alice reads both: {b}");
}

#[tokio::test]
async fn n2_451_bound_get_inherits_a_member_only_another_verb_declares_conditional() {
    n2_451(false).await;
}

#[tokio::test]
async fn n2_451_bound_get_inherits_a_member_only_another_verb_declares_atomic() {
    n2_451(true).await;
}

// ---- #449: the read set names the holder that supplied an inherited value ----

async fn n2_449(atomic: bool) {
    let Some(st) = hb_c1_state(atomic) else { return };
    let alice = tok("alice");
    let props = r#"[{"name":"pub","inherit":true,"acl":{"read":["public"],"write":["owner"]}}]"#;
    hb_c1_deploy(&st, &alice, "rs:decl", r#"function invoke(i){ return "d"; }"#, props).await;
    // `rs` holds FAR; the nearer `rs/m` holds NEAR; `rs/m/c` stores no `pub`.
    assert_eq!(put_json_as(&st, "/v1/rs", &alice, br#"{"pub":"FAR"}"#).await, StatusCode::NO_CONTENT);
    assert_eq!(put_json_as(&st, "/v1/rs/m", &alice, br#"{"pub":"NEAR"}"#).await, StatusCode::NO_CONTENT);
    assert_eq!(put_json_as(&st, "/v1/rs/m/c", &alice, br#"{"x":"1"}"#).await, StatusCode::NO_CONTENT);
    let (s, b) = upload_src_as(
        &st,
        &format!(
            "verb=rs/m/c:view&kind=function&exec=public&lang=text/javascript&produces={}",
            crate::discovery::PRESENTATION_MEDIA_TYPE.replace('+', "%2B")
        ),
        &alice,
        "text/javascript",
        r#"function invoke(i){ return JSON.stringify({v: obj.get("pub")}); }"#,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    assert_eq!(
        put_json_as(&st, "/v1/rs/m/c:view/props", &alice, props.as_bytes()).await,
        StatusCode::NO_CONTENT
    );
    let (s, h, b) = n2_get_headers_as(&st, "/v1/rs/m/c:view", &alice).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b.contains("NEAR"), "vacuity: the verb read the nearest holder's value: {b}");
    let rs = h
        .get("restact-read-set")
        .map(|v| v.to_str().unwrap().to_string())
        .unwrap_or_else(|| panic!("atomic={atomic}: the ui+json response carries a read set: {h:?}"));
    let paths: Vec<&str> = rs.split(", ").collect();
    assert!(paths.contains(&"rs/m/c"), "atomic={atomic}: the bound object is recorded: {rs}");
    assert!(
        paths.contains(&"rs/m"),
        "atomic={atomic}: the holder that supplied the inherited value is recorded: {rs}"
    );
    assert!(
        !paths.contains(&"rs"),
        "atomic={atomic}: only the holder that supplied the value, not a farther ancestor: {rs}"
    );
}

#[tokio::test]
async fn n2_449_read_set_records_the_holder_of_an_inherited_value_conditional() {
    n2_449(false).await;
}

#[tokio::test]
async fn n2_449_read_set_records_the_holder_of_an_inherited_value_atomic() {
    n2_449(true).await;
}

// ---- `final` stays write-once within one invocation --------------------------

const N2_FINAL_PROPS: &str = r#"[{"name":"once","final":true,"acl":{"read":["public"],"write":["public"]}}]"#;

async fn n2_final(atomic: bool) {
    let Some(st) = hb_c1_state(atomic) else { return };
    let alice = tok("alice");
    hb_c1_deploy(&st, &alice, "fz:decl", r#"function invoke(i){ return "d"; }"#, N2_FINAL_PROPS).await;
    assert_eq!(put_json_as(&st, "/v1/fz/1", &alice, br#"{"x":"1"}"#).await, StatusCode::NO_CONTENT);
    assert_eq!(put_json_as(&st, "/v1/fz/9", &alice, br#"{"x":"1"}"#).await, StatusCode::NO_CONTENT);
    hb_c1_deploy(
        &st,
        &alice,
        "fz/{id}:twice",
        r#"function invoke(i){
             var out = [];
             try { obj.set("once","a"); out.push("1:ok"); } catch(e){ out.push("1:"+e.message); }
             try { obj.set("once","b"); out.push("2:ok"); } catch(e){ out.push("2:"+e.message); }
             return out.join("|");
           }"#,
        "[]",
    )
    .await;
    let (s, b) = post_as(&st, "/v1/fz/1:twice", &alice, b"").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b.contains("1:ok") && !b.contains("2:ok") && b.contains("final"), "atomic={atomic}: bound: {b}");
    let (_, d) = get_as(&st, "/v1/fz/1", &alice).await;
    assert!(d.contains("\"once\":\"a\""), "atomic={atomic}: the first write stands: {d}");
    hb_c1_deploy(
        &st,
        &alice,
        "fzx:go",
        r#"function invoke(i){
             var out = [];
             try { obj.setAt("fz/9","once","a"); out.push("1:ok"); } catch(e){ out.push("1:"+e.message); }
             try { obj.setAt("fz/9","once","b"); out.push("2:ok"); } catch(e){ out.push("2:"+e.message); }
             return out.join("|");
           }"#,
        "[]",
    )
    .await;
    let (s, b) = post_as(&st, "/v1/fzx:go", &alice, b"").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b.contains("1:ok") && !b.contains("2:ok") && b.contains("final"), "atomic={atomic}: foreign: {b}");
    let (_, d) = get_as(&st, "/v1/fz/9", &alice).await;
    assert!(d.contains("\"once\":\"a\""), "atomic={atomic}: the first foreign write stands: {d}");
}

#[tokio::test]
async fn n2_final_member_is_write_once_within_an_invocation_conditional() {
    n2_final(false).await;
}

#[tokio::test]
async fn n2_final_member_is_write_once_within_an_invocation_atomic() {
    n2_final(true).await;
}

// ---- #449: query rows and shape name the holder of an inherited value --------

async fn n2_449_surfaces(atomic: bool) {
    let Some(st) = hb_c1_state(atomic) else { return };
    let alice = tok("alice");
    let props = r#"[{"name":"pub","inherit":true,"acl":{"read":["public"],"write":["owner"]}}]"#;
    hb_c1_deploy(&st, &alice, "qs:decl", r#"function invoke(i){ return "d"; }"#, props).await;
    // `qs` holds FAR; the nearer `qs/m` holds NEAR; `qs/m/c` stores no `pub`.
    assert_eq!(put_json_as(&st, "/v1/qs", &alice, br#"{"pub":"FAR"}"#).await, StatusCode::NO_CONTENT);
    assert_eq!(put_json_as(&st, "/v1/qs/m", &alice, br#"{"pub":"NEAR"}"#).await, StatusCode::NO_CONTENT);
    assert_eq!(put_json_as(&st, "/v1/qs/m/c", &alice, br#"{"x":"1"}"#).await, StatusCode::NO_CONTENT);
    for (name, src, shows) in [
        ("query", r#"function invoke(i){ return JSON.stringify(obj.query({prefix:"qs/m/", limit:10}).objects); }"#, "NEAR"),
        ("shape", r#"function invoke(i){ return JSON.stringify(obj.shapeAt("qs/m/c")); }"#, "\"pub\""),
    ] {
        let (s, b) = upload_src_as(
            &st,
            &format!(
                "verb=vw{name}/1:view&kind=function&exec=public&lang=text/javascript&produces={}",
                crate::discovery::PRESENTATION_MEDIA_TYPE.replace('+', "%2B")
            ),
            &alice,
            "text/javascript",
            src,
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{b}");
        assert_eq!(
            put_json_as(&st, &format!("/v1/vw{name}/1:view/props"), &alice, b"[]").await,
            StatusCode::NO_CONTENT
        );
        let (s, h, b) = n2_get_headers_as(&st, &format!("/v1/vw{name}/1:view"), &alice).await;
        assert_eq!(s, StatusCode::OK, "{b}");
        assert!(b.contains(shows), "vacuity: {name} shows the inherited member: {b}");
        let rs = h
            .get("restact-read-set")
            .map(|v| v.to_str().unwrap().to_string())
            .unwrap_or_else(|| panic!("atomic={atomic} {name}: read set missing: {h:?}"));
        let paths: Vec<&str> = rs.split(", ").collect();
        assert!(paths.contains(&"qs/m/c"), "atomic={atomic} {name}: the object read is recorded: {rs}");
        assert!(paths.contains(&"qs/m"), "atomic={atomic} {name}: the holder is recorded: {rs}");
        assert!(!paths.contains(&"qs"), "atomic={atomic} {name}: only the nearest holder: {rs}");
    }
}

#[tokio::test]
async fn n2_449_query_and_shape_record_the_holder_of_an_inherited_value_conditional() {
    n2_449_surfaces(false).await;
}

#[tokio::test]
async fn n2_449_query_and_shape_record_the_holder_of_an_inherited_value_atomic() {
    n2_449_surfaces(true).await;
}

// ---- presentation verbs (ADR-0056): discovery token, `role: "view"`, wire headers ----

#[tokio::test]
async fn presentation_verbs_token_and_view_role_in_discovery() {
    let st = fresh_state();
    let view_q = "&kind=function&produces=application%2Fvnd.restact.ui%2Bjson";
    let wasm = component_with_no_imports();
    deploy_demo(&st, &format!("verb=pv/home:homeView{view_q}"), &wasm).await;
    // Negative: a reserved accessor name with the same `produces` keeps its accessor role.
    deploy_demo(&st, &format!("verb=pv/{{id}}:get{view_q}"), &wasm).await;
    // Negative: a function that declares no `produces` carries no role.
    deploy_demo(&st, "verb=pv/plain:fn&kind=function", &wasm).await;

    let (s, body) = get(&st, "/.well-known/restact").await;
    assert_eq!(s, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    let feats = v["service"]["features"].as_array().unwrap();
    assert!(feats.iter().any(|f| f == "presentation-verbs"), "feature advertised: {feats:?}");

    let verb = |route: &str| {
        v["verbs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["route"] == route)
            .unwrap_or_else(|| panic!("{route} in discovery"))["verb"]
            .clone()
    };
    let view = verb("pv/home:homeView");
    assert_eq!(view["role"], "view");
    assert_eq!(view["produces"], "application/vnd.restact.ui+json");

    let accessor = verb("pv/{id}:get");
    assert_eq!(accessor["role"], "accessor", "a reserved name is not retagged as a view");
    assert_eq!(accessor["produces"], "application/vnd.restact.ui+json");

    let plain = verb("pv/plain:fn");
    assert!(plain.get("role").is_none(), "no produces, no role: {plain}");
}

#[tokio::test]
async fn presentation_verb_response_carries_ui_media_type_and_nosniff() {
    let store: Arc<dyn crate::store::Store> = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("build executor");
    let handler: crate::wasm_exec::NativeHandler =
        std::sync::Arc::new(|_ctx| Ok(br#"{"type":"page"}"#.to_vec()));
    register_probe(
        &exec,
        "probe:uiview",
        crate::policy::Policy::default_for("anonymous"),
        false,
        Some(crate::discovery::PRESENTATION_MEDIA_TYPE),
        handler.clone(),
    );
    register_probe(
        &exec,
        "probe:plainjson",
        crate::policy::Policy::default_for("anonymous"),
        false,
        None,
        handler,
    );
    let st = mk_state(Arc::new(exec), None, Default::default());

    let (s, h) = get_headers(&st, "/v1/probe:uiview").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        h.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()),
        Some(crate::discovery::PRESENTATION_MEDIA_TYPE)
    );
    assert_eq!(h.get("x-content-type-options").and_then(|v| v.to_str().ok()), Some("nosniff"));

    // A verb that declares no `produces` is not served as the UI media type.
    let (s, h) = get_headers(&st, "/v1/probe:plainjson").await;
    assert_eq!(s, StatusCode::OK);
    assert_ne!(
        h.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()),
        Some(crate::discovery::PRESENTATION_MEDIA_TYPE)
    );
}
