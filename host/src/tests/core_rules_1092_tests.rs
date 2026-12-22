//! restactd#1092 (PR A, items 1-4): the host side of the split core's rules. Written FIRST (TDD).
//!
//! 1. `Restact-Read-Set`(`-Coarse`) is emitted only where `targeted-invalidation` is advertised.
//! 2. A credential naming `aud: restact-delegated` is `401` where `delegated-tokens` is not
//!    advertised, on every carrier (HS256, OIDC, trusted header, custom route, MCP, SSE).
//! 3. Every `on[A-Z]...` verb name is a hook name: legal only as an ACTION. `onFoo` as a function
//!    is `400 InvalidAccessor` (like `onCreate` as a function today). `on`, `online`,
//!    `onboardUser` are ordinary names. An `onFoo` action gains NO lifecycle-hook elevation.
//! 4. `?input=` carries a function's input on every GET path (`query-input` is a core token).
//!
//! Tests that already hold say so in their doc comment ("already holds - pins it"); the rest are red
//! against the tree where #1092 is not implemented. Every test name starts with `c1092_`.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::store::{MemStore, Store};
use crate::tests::grants_tests::{backends, token, uniq, SECRET};
use crate::tests::sec_principal_tests::{build, rq, stock, trusted_x_user, Cfg, OidcKey};
use crate::wasm_exec::WasmtimeExecutor;

// =========================================================================
// shared plumbing
// =========================================================================

fn runner_path() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm")
}

fn have_runner() -> bool {
    if runner_path().exists() {
        return true;
    }
    assert!(
        std::env::var("RESTACT_REQUIRE_JS").as_deref() != Ok("1"),
        "RESTACT_REQUIRE_JS=1 but js-runner unavailable (#1092 tests)"
    );
    false
}

async fn send(st: &Arc<AppState>, req: Request<Body>) -> (StatusCode, HeaderMap, String) {
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.expect("response");
    let (status, headers) = (resp.status(), resp.headers().clone());
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    (status, headers, String::from_utf8_lossy(&bytes).to_string())
}

async fn get(st: &Arc<AppState>, uri: &str, body: &str) -> (StatusCode, HeaderMap, String) {
    send(st, Request::builder().method("GET").uri(uri).body(Body::from(body.to_string())).unwrap()).await
}

/// A fresh anonymous state with the eventing / isolation flags set as given.
fn state_with(exec: WasmtimeExecutor, events: bool, isolation: bool) -> Arc<AppState> {
    let mut st = crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default());
    {
        let m = Arc::get_mut(&mut st).expect("sole owner of a fresh AppState");
        m.events_enabled = events;
        m.process_isolation = isolation;
    }
    st
}

fn native(
    exec: &WasmtimeExecutor,
    route: &str,
    kind: crate::wasm_exec::VerbKind,
    produces: Option<&str>,
    granted_data: bool,
    h: impl Fn(&mut crate::wasm_exec::NativeCtx) -> Result<Vec<u8>, crate::wasm_exec::InvocationError>
        + Send
        + Sync
        + 'static,
) {
    let mut spec = crate::wasm_exec::NativeVerbSpec::new(kind, crate::policy::Policy::default_for("anonymous"));
    spec.granted_data = granted_data;
    spec.produces = produces.map(str::to_string);
    let handler: crate::wasm_exec::NativeHandler = Arc::new(move |ctx| h(ctx));
    exec.register_native_verb(route, spec, handler);
}

// =========================================================================
// Item 1 -- Restact-Read-Set only with targeted-invalidation
// =========================================================================

fn read_set_state(events: bool, isolation: bool) -> Arc<AppState> {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    for p in ["pub/1", "pub/2"] {
        let mut attrs = std::collections::BTreeMap::new();
        attrs.insert("k".to_string(), Value::from("v".to_string()));
        store.put_attrs(p, &attrs).unwrap();
    }
    let exec = WasmtimeExecutor::new(store).expect("executor");
    native(
        &exec,
        "probe:view",
        crate::wasm_exec::VerbKind::Function,
        Some(crate::discovery::PRESENTATION_MEDIA_TYPE),
        true,
        |ctx| {
            let _ = ctx.get_at("pub/1", "k");
            let _ = ctx.get_at("pub/2", "k");
            Ok(b"{}".to_vec())
        },
    );
    state_with(exec, events, isolation)
}

async fn advertises_targeted_invalidation(st: &Arc<AppState>) -> bool {
    let (s, _, b) = get(st, "/.well-known/restact", "").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let doc: Value = serde_json::from_str(&b).expect("discovery json");
    doc["service"]["features"].as_array().expect("features").iter().any(|f| f == "targeted-invalidation")
}

/// Returns (status, has Restact-Read-Set, has Restact-Read-Set-Coarse) for the ui+json probe.
async fn read_set_headers(st: &Arc<AppState>) -> (bool, bool) {
    let (s, h, b) = get(st, "/act/probe:view", "").await;
    // The intercept fired: the verb ran and answered ui+json (so an absent header is the gate, not a miss).
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(
        h.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()),
        Some(crate::discovery::PRESENTATION_MEDIA_TYPE),
        "the probe answers ui+json"
    );
    (h.contains_key("restact-read-set"), h.contains_key("restact-read-set-coarse"))
}

/// RED: with eventing off, `targeted-invalidation` is not advertised, so no ui+json response may
/// carry either header.
async fn c1092_read_set_headers_absent_when_eventing_is_off() {
    let st = read_set_state(false, false);
    assert!(!advertises_targeted_invalidation(&st).await, "control: eventing off withholds the token");
    let (exact, coarse) = read_set_headers(&st).await;
    assert!(
        !exact && !coarse,
        "no Restact-Read-Set(-Coarse) without the advertisement (exact={exact}, coarse={coarse})"
    );
}

/// RED: under process isolation the token is withheld (the worker's reads never reach the parent),
/// so the headers must be too.
async fn c1092_read_set_headers_absent_under_process_isolation() {
    let st = read_set_state(true, true);
    assert!(!advertises_targeted_invalidation(&st).await, "control: process isolation withholds the token");
    let (exact, coarse) = read_set_headers(&st).await;
    assert!(
        !exact && !coarse,
        "no Restact-Read-Set(-Coarse) without the advertisement (exact={exact}, coarse={coarse})"
    );
}

/// Already holds - pins it: eventing on, in-process: advertised AND emitted, with the exact value.
async fn c1092_read_set_header_present_when_advertised() {
    let st = read_set_state(true, false);
    assert!(advertises_targeted_invalidation(&st).await, "control: the token is advertised");
    let (s, h, _) = get(&st, "/act/probe:view", "").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h.get("restact-read-set").and_then(|v| v.to_str().ok()), Some("pub/1, pub/2"));
}

/// The advertisement and the headers are one switch: over the whole (events x isolation) matrix the
/// header is emitted iff discovery advertises the token. RED on the three unadvertised cells.
async fn c1092_read_set_headers_follow_the_advertisement() {
    for events in [true, false] {
        for isolation in [false, true] {
            let st = read_set_state(events, isolation);
            let advertised = advertises_targeted_invalidation(&st).await;
            let (exact, coarse) = read_set_headers(&st).await;
            assert_eq!(
                exact || coarse,
                advertised,
                "events={events} isolation={isolation}: headers emitted ({exact}/{coarse}) must equal advertised ({advertised})"
            );
        }
    }
}

/// A coarse (overflow) read set is gated the same way: more than 32 reads, eventing off -> no
/// `Restact-Read-Set-Coarse` either. RED.
async fn c1092_coarse_read_set_header_absent_when_eventing_is_off() {
    for events in [true, false] {
        let store: Arc<dyn Store> = Arc::new(MemStore::new());
        for i in 0..40 {
            let mut attrs = std::collections::BTreeMap::new();
            attrs.insert("k".to_string(), Value::from("v".to_string()));
            store.put_attrs(&format!("wide/{i}"), &attrs).unwrap();
        }
        let exec = WasmtimeExecutor::new(store).expect("executor");
        native(
            &exec,
            "probe:view",
            crate::wasm_exec::VerbKind::Function,
            Some(crate::discovery::PRESENTATION_MEDIA_TYPE),
            true,
            |ctx| {
                for i in 0..40 {
                    let _ = ctx.get_at(&format!("wide/{i}"), "k");
                }
                Ok(b"{}".to_vec())
            },
        );
        let st = state_with(exec, events, false);
        let (exact, coarse) = read_set_headers(&st).await;
        if events {
            assert!(
                coarse && !exact,
                "control (eventing on): overflow answers the coarse header (exact={exact}, coarse={coarse})"
            );
        } else {
            assert!(
                !exact && !coarse,
                "eventing off: no read-set header of either form (exact={exact}, coarse={coarse})"
            );
        }
    }
}

#[tokio::test]
async fn c1092_read_set_headers_gating_matrix() {
    crate::tests::test_support::run_async_cases!(
        c1092_read_set_headers_absent_when_eventing_is_off,
        c1092_read_set_headers_absent_under_process_isolation,
        c1092_read_set_header_present_when_advertised,
        c1092_read_set_headers_follow_the_advertisement,
        c1092_coarse_read_set_header_absent_when_eventing_is_off,
    );
}

// =========================================================================
// Item 2 -- a delegated-aud credential is 401 where delegation is not advertised
// =========================================================================

fn hs256_delegated(aud: Value) -> String {
    let now = crate::store::now_unix();
    crate::auth::mint_hs256(&json!({"sub": "alice", "aud": aud, "exp": now + 600}), SECRET)
}

fn oidc_delegated(key: &OidcKey, aud: Value) -> String {
    key.token_with("alice@example.com", json!({"aud": aud}))
}

fn delegated_audiences() -> Vec<(&'static str, Value)> {
    vec![
        ("array [other, delegated]", json!(["other", crate::auth::DELEGATED_AUD])),
        ("array [delegated, other]", json!([crate::auth::DELEGATED_AUD, "other"])),
    ]
}

fn assert_401(r: &crate::tests::grants_tests::Resp, what: &str) {
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{what}: want 401, got {}: {}", r.status, r.text);
    assert_eq!(r.json["restact_code"], json!("unauthorized"), "{what}: {}", r.text);
}

/// Already holds - pins it: HS256, delegation OFF: every spelling of the delegated audience is 401;
/// an ordinary token is the control.
async fn c1092_hs256_delegated_aud_is_401_when_delegation_is_off() {
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg { off: true, ..Cfg::default() });
        let ok = stock(&st, "GET", &format!("/act/{}", uniq("c1092")), Some(&token("alice")), &[], None).await;
        assert_ne!(ok.status, StatusCode::UNAUTHORIZED, "[{n}] control: an ordinary token is served: {}", ok.text);
        let mut auds = delegated_audiences();
        auds.push(("string", json!(crate::auth::DELEGATED_AUD)));
        for (what, aud) in auds {
            let r = stock(&st, "GET", &format!("/act/{}", uniq("c1092")), Some(&hs256_delegated(aud)), &[], None).await;
            assert_401(&r, &format!("[{n}] hs256 {what}"));
        }
    }
}

/// RED: OIDC, delegation OFF. A verified token whose `aud` holds the configured audience AND
/// `restact-delegated` is an ordinary principal today; it must be 401. Control: the same key's
/// ordinary token is served.
async fn c1092_oidc_delegated_aud_is_401_when_delegation_is_off() {
    let key = OidcKey::generate();
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg { oidc: Some(key.jwks.clone()), off: true, ..Cfg::default() });
        let ok =
            stock(&st, "GET", &format!("/act/{}", uniq("c1092")), Some(&key.token("alice@example.com")), &[], None)
                .await;
        assert_ne!(ok.status, StatusCode::UNAUTHORIZED, "[{n}] control: an ordinary OIDC token is served: {}", ok.text);
        for (what, extra) in [
            ("[configured, delegated]", json!(["restact-test", crate::auth::DELEGATED_AUD])),
            ("[delegated, configured]", json!([crate::auth::DELEGATED_AUD, "restact-test"])),
            ("[configured, other, delegated]", json!(["restact-test", "other", crate::auth::DELEGATED_AUD])),
        ] {
            let r =
                stock(&st, "GET", &format!("/act/{}", uniq("c1092")), Some(&oidc_delegated(&key, extra)), &[], None)
                    .await;
            assert_401(&r, &format!("[{n}] oidc {what}"));
        }
        // Not the configured audience at all: refused for that reason today (already holds).
        let r = stock(
            &st,
            "GET",
            &format!("/act/{}", uniq("c1092")),
            Some(&oidc_delegated(&key, json!(crate::auth::DELEGATED_AUD))),
            &[],
            None,
        )
        .await;
        assert_401(&r, &format!("[{n}] oidc string delegated aud only"));
    }
}

/// RED: the OIDC refusal is unconditional. Delegated tokens are HS256-only on this host, so an OIDC
/// credential naming the audience is never a valid delegated credential, even with delegation LIVE.
async fn c1092_oidc_delegated_aud_is_401_when_delegation_is_live_too() {
    let key = OidcKey::generate();
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg { oidc: Some(key.jwks.clone()), ..Cfg::default() });
        assert!(crate::tests::sec_principal_tests::grants_mounted(&st), "[{n}] control: delegation is live");
        let r = stock(
            &st,
            "GET",
            &format!("/act/{}", uniq("c1092")),
            Some(&oidc_delegated(&key, json!(["restact-test", crate::auth::DELEGATED_AUD]))),
            &[],
            None,
        )
        .await;
        assert_401(&r, &format!("[{n}] oidc, delegation live"));
    }
}

/// Already holds - pins it: trusted identity header + a delegated bearer is 401 with delegation OFF
/// (`d4_trusted_header_with_a_delegated_bearer_is_401` pins the delegation-live half). The bearer is
/// unverifiable here (wrong key) on purpose: the refusal reads `aud` and only ever refuses.
async fn c1092_trusted_header_with_a_delegated_bearer_is_401_when_delegation_is_off() {
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg { off: true, trusted: trusted_x_user(), ..Cfg::default() });
        let uri = format!("/act/{}", uniq("c1092"));
        let ok = stock(&st, "GET", &uri, Some(&token("alice")), &[("X-Forwarded-User", "proxy-user")], None).await;
        assert_ne!(ok.status, StatusCode::UNAUTHORIZED, "[{n}] control: header + ordinary bearer: {}", ok.text);
        for (what, aud) in delegated_audiences().into_iter().chain([("string", json!(crate::auth::DELEGATED_AUD))]) {
            let r =
                stock(&st, "GET", &uri, Some(&hs256_delegated(aud)), &[("X-Forwarded-User", "proxy-user")], None).await;
            assert_401(&r, &format!("[{n}] header + hs256 delegated {what}"));
        }
    }
}

/// A custom route presenting a delegated bearer, delegation OFF: HS256 (already holds - pins it) and
/// OIDC (RED: the handler runs today). The handler must never run.
async fn c1092_custom_route_refuses_a_delegated_bearer_when_delegation_is_off() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let key = OidcKey::generate();
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg { oidc: Some(key.jwks.clone()), off: true, ..Cfg::default() });
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        let handler: crate::RouteHandler = Arc::new(move |_rc: crate::RouteContext| {
            h.fetch_add(1, Ordering::SeqCst);
            Ok(crate::RouteResponse::json(b"{\"ran\":true}".to_vec()))
        });
        let mut hb = crate::HostBuilder::new().register_route("GET", "/c1092/ping", handler);
        let app = crate::build_router(st.clone(), hb.take_routes());
        let ok = rq(app.clone(), "GET", "/c1092/ping", Some(&key.token("alice@example.com")), &[], None, "").await;
        assert_eq!(
            ok.status,
            StatusCode::OK,
            "[{n}] control: an ordinary OIDC bearer reaches the handler: {}",
            ok.text
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1, "[{n}] control: the handler ran");
        for (what, tok) in [
            ("hs256", hs256_delegated(json!(crate::auth::DELEGATED_AUD))),
            ("oidc", oidc_delegated(&key, json!(["restact-test", crate::auth::DELEGATED_AUD]))),
        ] {
            let before = hits.load(Ordering::SeqCst);
            let r = rq(app.clone(), "GET", "/c1092/ping", Some(&tok), &[], None, "").await;
            assert_401(&r, &format!("[{n}] custom route, {what}"));
            assert_eq!(hits.load(Ordering::SeqCst), before, "[{n}] custom route, {what}: the handler ran");
        }
    }
}

/// The remote MCP facet runs the same chain: a delegated-aud bearer is the HTTP `401` there too.
async fn c1092_mcp_refuses_a_delegated_bearer_when_delegation_is_off() {
    let key = OidcKey::generate();
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg { oidc: Some(key.jwks.clone()), off: true, mcp: true, ..Cfg::default() });
        let mcp = |tok: String| {
            let st = st.clone();
            async move {
                let r = Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header(header::HOST, "localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::ACCEPT, "application/json, text/event-stream")
                    .header("mcp-protocol-version", "2025-11-25")
                    .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                    .body(Body::from(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "list_verbs", "arguments": {}}}).to_string()))
                    .unwrap();
                let resp = crate::build_router(st, Vec::new()).oneshot(r).await.expect("response");
                let (status, headers) = (resp.status(), resp.headers().clone());
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
                let text = String::from_utf8_lossy(&bytes).to_string();
                let json: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                (status, headers, text, json)
            }
        };
        let (_, _, t, c) = mcp(key.token("alice@example.com")).await;
        assert_eq!(c["result"]["isError"], json!(false), "[{n}] control: {t}");
        for (what, tok) in [
            ("hs256", hs256_delegated(json!(crate::auth::DELEGATED_AUD))),
            ("oidc", oidc_delegated(&key, json!(["restact-test", crate::auth::DELEGATED_AUD]))),
        ] {
            let (s, h, t, r) = mcp(tok).await;
            assert_eq!(s, StatusCode::UNAUTHORIZED, "[{n}] mcp {what}: {t}");
            assert!(h.contains_key(header::WWW_AUTHENTICATE), "[{n}] mcp {what}: {h:?}");
            assert_eq!(r["restact_code"], json!("unauthorized"), "[{n}] mcp {what}: {t}");
        }
    }
}

/// RED: the SSE stream (`Accept: text/event-stream`) authenticates through the same chain. Status
/// only is read (a 200 would be an unbounded stream).
async fn c1092_sse_refuses_a_delegated_bearer_when_delegation_is_off() {
    let key = OidcKey::generate();
    let b = backends().into_iter().next().expect("backend");
    let st = build(b.store.clone(), Cfg { oidc: Some(key.jwks.clone()), off: true, ..Cfg::default() });
    for (what, tok) in [
        ("hs256", hs256_delegated(json!(crate::auth::DELEGATED_AUD))),
        ("oidc", oidc_delegated(&key, json!(["restact-test", crate::auth::DELEGATED_AUD]))),
    ] {
        let req = Request::builder()
            .method("GET")
            .uri("/act/c1092sse")
            .header(header::ACCEPT, "text/event-stream")
            .header(header::AUTHORIZATION, format!("Bearer {tok}"))
            .body(Body::empty())
            .unwrap();
        let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.expect("response");
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "sse {what}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn c1092_delegated_aud_401_across_all_carriers() {
    crate::tests::test_support::run_async_cases!(
        c1092_hs256_delegated_aud_is_401_when_delegation_is_off,
        c1092_oidc_delegated_aud_is_401_when_delegation_is_off,
        c1092_oidc_delegated_aud_is_401_when_delegation_is_live_too,
        c1092_trusted_header_with_a_delegated_bearer_is_401_when_delegation_is_off,
        c1092_custom_route_refuses_a_delegated_bearer_when_delegation_is_off,
        c1092_mcp_refuses_a_delegated_bearer_when_delegation_is_off,
        c1092_sse_refuses_a_delegated_bearer_when_delegation_is_off,
    );
}

// =========================================================================
// Item 3 -- every on[A-Z]... name is a hook name: legal as an ACTION only
// =========================================================================

/// A JS-capable, auth-on state (alice/bob tokens via `token()`).
fn js_state(store: Arc<dyn Store>) -> Option<Arc<AppState>> {
    if !have_runner() {
        return None;
    }
    let st = build(store, Cfg::default());
    crate::bootstrap::bootstrap_js_runner(&st, runner_path().to_str().expect("utf8 path"));
    Some(st)
}

async fn deploy_js(
    st: &Arc<AppState>,
    tok: &str,
    verb: &str,
    kind: &str,
    src: &str,
) -> crate::tests::grants_tests::Resp {
    let q = format!(
        "/act/modules?verb={}&kind={kind}&lang=text/javascript&exec=public",
        verb.replace('{', "%7B").replace('}', "%7D")
    );
    rq(crate::build_router(st.clone(), Vec::new()), "POST", &q, Some(tok), &[], Some("text/javascript"), src).await
}

const SRC_OK: &str = r#"function invoke(i){ return "ok"; }"#;

/// Names that are NOT hook names (`on` + a non-uppercase char, or too short) stay ordinary.
const ORDINARY: &[&str] = &["on", "online", "onboardUser", "onfoo", "on1x", "one"];
/// `on` + an ASCII uppercase letter: hook names. `onCreate`/`onChange`/`onDelete` are the defined ones.
const UNDEFINED_HOOKS: &[&str] = &["onFoo", "onA", "onEnter", "onPoke", "onCheckpoint", "onEvent", "onSay"];
const DEFINED_HOOKS: &[&str] = &["onCreate", "onChange", "onDelete"];

fn assert_hook_kind_refusal(r: &crate::tests::grants_tests::Resp, what: &str) {
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{what}: want 400, got {}: {}", r.status, r.text);
    assert!(r.text.contains("action"), "{what}: the refusal says an action is required: {}", r.text);
}

/// RED for the undefined names, already holds for `onCreate`/`onChange`/`onDelete`: a hook name
/// deployed as a FUNCTION is `400 InvalidAccessor`, on the JS source path.
async fn c1092_hook_names_deployed_as_functions_are_400_source_path() {
    let Some(st) = js_state(Arc::new(MemStore::new())) else { return };
    let alice = token("alice");
    for name in UNDEFINED_HOOKS.iter().chain(DEFINED_HOOKS) {
        let r = deploy_js(&st, &alice, &format!("{}:{name}", uniq("h1092")), "function", SRC_OK).await;
        assert_hook_kind_refusal(&r, &format!("{name} as a function"));
    }
}

/// Already holds - pins it: a hook name deployed as an ACTION is accepted (the three defined ones as
/// hooks; the others as the hook that name denotes, which this server simply never fires), and the
/// non-hook names are accepted as either kind.
async fn c1092_hook_names_as_actions_and_ordinary_names_as_either_kind_deploy_source_path() {
    let Some(st) = js_state(Arc::new(MemStore::new())) else { return };
    let alice = token("alice");
    for name in UNDEFINED_HOOKS.iter().chain(DEFINED_HOOKS) {
        let r = deploy_js(&st, &alice, &format!("{}:{name}", uniq("h1092")), "action", SRC_OK).await;
        assert_eq!(r.status, StatusCode::CREATED, "{name} as an action: {}", r.text);
    }
    for name in ORDINARY {
        for kind in ["function", "action"] {
            let r = deploy_js(&st, &alice, &format!("{}:{name}", uniq("h1092")), kind, SRC_OK).await;
            assert_eq!(r.status, StatusCode::CREATED, "{name} as a {kind}: {}", r.text);
        }
    }
}

/// The same rule on the bound (`{id}`) route spelling.
async fn c1092_hook_name_on_a_bound_route_follows_the_same_rule() {
    let Some(st) = js_state(Arc::new(MemStore::new())) else { return };
    let alice = token("alice");
    let obj = uniq("b1092");
    let r = deploy_js(&st, &alice, &format!("{obj}/{{id}}:onFoo"), "function", SRC_OK).await;
    assert_hook_kind_refusal(&r, "bound onFoo as a function");
    let r = deploy_js(&st, &alice, &format!("{obj}/{{id}}:onFoo"), "action", SRC_OK).await;
    assert_eq!(r.status, StatusCode::CREATED, "bound onFoo as an action: {}", r.text);
    let r = deploy_js(&st, &alice, &format!("{obj}/{{id}}:online"), "function", SRC_OK).await;
    assert_eq!(r.status, StatusCode::CREATED, "bound online as a function: {}", r.text);
}

/// RED (onFoo): the wasm path. `verb_component` is a real valid component, so a refusal here is the
/// kind rule and not a compile failure; an accepted `onFoo` action is 201.
async fn c1092_hook_names_follow_the_kind_rule_on_the_wasm_path() {
    let st = build(Arc::new(MemStore::new()), Cfg::default());
    let alice = token("alice");
    let wasm = crate::tests::link_at_deploy_tests::verb_component("");
    let deploy = |verb: String, kind: &'static str| {
        let (st, alice, wasm) = (st.clone(), alice.clone(), wasm.clone());
        async move {
            let q = format!("/act/modules?verb={verb}&kind={kind}&exec=public");
            let req = Request::builder()
                .method("POST")
                .uri(q)
                .header(header::AUTHORIZATION, format!("Bearer {alice}"))
                .header(header::CONTENT_TYPE, "application/wasm")
                .body(Body::from(wasm))
                .unwrap();
            let (s, _, b) = send(&st, req).await;
            (s, b)
        }
    };
    // Control: an ordinary function deploys, so the fixture is deployable.
    let (s, b) = deploy(format!("{}:online", uniq("w1092")), "function").await;
    assert_eq!(s, StatusCode::CREATED, "control: online as a function: {b}");
    for name in UNDEFINED_HOOKS.iter().chain(DEFINED_HOOKS) {
        let (s, b) = deploy(format!("{}:{name}", uniq("w1092")), "function").await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "wasm {name} as a function: {b}");
        assert!(b.contains("action"), "wasm {name} as a function: the refusal says an action is required: {b}");
        let (s, b) = deploy(format!("{}:{name}", uniq("w1092")), "action").await;
        assert_eq!(s, StatusCode::CREATED, "wasm {name} as an action: {b}");
    }
}

/// Negative: an `onFoo` ACTION is not a lifecycle hook. The host never fires it on a data-plane
/// mutation, while `onCreate` (the control, same shape) is fired by the same PUT.
async fn c1092_an_undefined_hook_name_is_not_fired_by_a_put() {
    let Some(st) = js_state(Arc::new(MemStore::new())) else { return };
    let alice = token("alice");
    let (obj, fired, created) = (uniq("o1092"), uniq("fired"), uniq("created"));
    let write = |target: &str| format!(r#"function invoke(i){{ obj.setAt("{target}","k","yes"); return "ok"; }}"#);
    for (name, target) in [("onFoo", &fired), ("onCreate", &created)] {
        let r = deploy_js(&st, &alice, &format!("{obj}/{{id}}:{name}"), "action", &write(target)).await;
        assert_eq!(r.status, StatusCode::CREATED, "{name}: {}", r.text);
    }
    let app = || crate::build_router(st.clone(), Vec::new());
    let put =
        rq(app(), "PUT", &format!("/act/{obj}/1"), Some(&alice), &[], Some("application/json"), r#"{"color":"red"}"#)
            .await;
    assert_eq!(put.status, StatusCode::CREATED, "{}", put.text);
    let mut control = None;
    for _ in 0..50 {
        let r = rq(app(), "GET", &format!("/act/{created}"), Some(&alice), &[], None, "").await;
        if r.status == StatusCode::OK {
            control = Some(r);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(control.is_some(), "control: onCreate must have fired on the PUT (else this test proves nothing)");
    let r = rq(app(), "GET", &format!("/act/{fired}"), Some(&alice), &[], None, "").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "an onFoo action must not be fired by the host: {}", r.text);
}

/// Negative: an `onFoo` action gains no elevation. It runs as its CALLER (bob), where a defined hook
/// runs under the registrant's authority. Probed by what the verb can write: alice owns `guarded`
/// (only alice may write); bob invoking `onFoo` must NOT be able to write it.
async fn c1092_an_undefined_hook_name_runs_as_its_caller_without_elevation() {
    let Some(st) = js_state(Arc::new(MemStore::new())) else { return };
    let (alice, bob) = (token("alice"), token("bob"));
    let (guarded, v) = (uniq("guarded"), uniq("v1092"));
    let app = || crate::build_router(st.clone(), Vec::new());
    let put = rq(
        app(),
        "PUT",
        &format!("/act/{guarded}"),
        Some(&alice),
        &[],
        Some("application/json"),
        r#"{"k":"alice","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}"#,
    )
    .await;
    assert_eq!(put.status, StatusCode::CREATED, "{}", put.text);
    let src = format!(
        r#"function invoke(i){{ obj.setAt("{guarded}","k","pwned-by-"+caller.subject()); return caller.subject(); }}"#
    );
    // Control: a plain action named `bump` is unprivileged; `onFoo`, called by bob, must be the same. (Host-fired
    // elevation of the defined hooks is probed by `c1092_an_undefined_hook_name_is_not_fired_by_a_put`.)
    // Neither, called by bob, has authority over alice's object.
    for name in ["bump", "onFoo"] {
        let r = deploy_js(&st, &alice, &format!("{v}:{name}"), "action", &src).await;
        assert_eq!(r.status, StatusCode::CREATED, "{name}: {}", r.text);
        let call = rq(app(), "POST", &format!("/act/{v}:{name}"), Some(&bob), &[], Some("text/plain"), "").await;
        let seen = rq(app(), "GET", &format!("/act/{guarded}"), Some(&alice), &[], None, "").await;
        assert_eq!(
            seen.json["k"],
            json!("alice"),
            "{name}: bob's call wrote alice's guarded object (call: {} {}): {}",
            call.status,
            call.text,
            seen.text
        );
    }
}

/// What `is_lifecycle_hook` really gates, shown on `onFoo` against the `onCreate` control (the
/// firing and runs-as-owner behaviour is pinned by the two tests above).
///
/// (a) the owner-only gate on replacing a hook's code: a non-owner with a `write` grant on the verb
///     may replace an ordinary action's and an `onFoo`'s code, but is `403` for `onCreate`'s.
/// (b) the reown outcome pauses `onCreate` but not `onFoo` (`ReownVerbOutcome::for_record`, which is
///     what `/admin/reown` and its `dryRun` report as `paused`).
/// (c) the delegation stamp (deploy.rs / manage.rs) is not pinned here: it needs a delegated write,
///     which this file has no fixture for; it reads the same `is_lifecycle_hook`.
async fn c1092_an_onfoo_action_gets_none_of_the_three_hooks_gates() {
    let Some(st) = js_state(Arc::new(MemStore::new())) else { return };
    let (alice, bob) = (token("alice"), token("bob"));
    let obj = uniq("g1092");
    let app = || crate::build_router(st.clone(), Vec::new());
    let routes: Vec<(String, bool)> = vec![
        (format!("{obj}/{{id}}:onCreate"), true),
        (format!("{obj}/{{id}}:onFoo"), false),
        (format!("{obj}/{{id}}:bump"), false),
    ];
    for (route, _) in &routes {
        let r = deploy_js(&st, &alice, route, "action", SRC_OK).await;
        assert_eq!(r.status, StatusCode::CREATED, "{route}: {}", r.text);
        // alice grants write on the verb to everyone: the gate under test is the one `write` does not lift.
        let enc = route.replace('{', "%7B").replace('}', "%7D");
        let got = rq(app(), "GET", &format!("/act/{enc}/policy"), Some(&alice), &[], None, "").await;
        assert_eq!(got.status, StatusCode::OK, "{route}: {}", got.text);
        let mut pol = got.json.clone();
        pol["write"] = json!(["public"]);
        let put = rq(
            app(),
            "PUT",
            &format!("/act/{enc}/policy"),
            Some(&alice),
            &[],
            Some("application/json"),
            &pol.to_string(),
        )
        .await;
        assert!(put.status.is_success(), "{route}: widen write: {} {}", put.status, put.text);
    }
    for (route, is_hook) in &routes {
        let enc = route.replace('{', "%7B").replace('}', "%7D");
        // (a) bob replaces the code.
        let r = rq(
            app(),
            "PUT",
            &format!("/act/{enc}/code"),
            Some(&bob),
            &[],
            Some("text/javascript"),
            r#"function invoke(i){ return "bob"; }"#,
        )
        .await;
        if *is_hook {
            assert_eq!(
                r.status,
                StatusCode::FORBIDDEN,
                "(a) {route}: a non-owner may not replace hook code: {}",
                r.text
            );
        } else {
            assert!(
                r.status.is_success(),
                "(a) {route}: a write-grantee replaces ordinary code, got {}: {}",
                r.status,
                r.text
            );
        }
        // (b) + (c) from the stored record.
        let rec = st.store.deployment(route).expect("store read").expect("record");
        assert_eq!(
            crate::executors::ReownVerbOutcome::for_record(&rec).paused,
            *is_hook,
            "(b) {route}: reown pauses only the three hooks"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn c1092_hook_name_rules_and_elevation_gates() {
    crate::tests::test_support::run_async_cases!(
        c1092_hook_names_deployed_as_functions_are_400_source_path,
        c1092_hook_names_as_actions_and_ordinary_names_as_either_kind_deploy_source_path,
        c1092_hook_name_on_a_bound_route_follows_the_same_rule,
        c1092_hook_names_follow_the_kind_rule_on_the_wasm_path,
        c1092_an_undefined_hook_name_is_not_fired_by_a_put,
        c1092_an_undefined_hook_name_runs_as_its_caller_without_elevation,
        c1092_an_onfoo_action_gets_none_of_the_three_hooks_gates,
    );
}

// =========================================================================
// Item 4 -- `?input=` is a MUST: every function GET path takes it
// =========================================================================

fn echo_state() -> Arc<AppState> {
    let exec = WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor");
    let echo = |ctx: &mut crate::wasm_exec::NativeCtx| Ok(ctx.input().to_vec());
    for route in ["qi:echo", "qi/{id}:echo", "qa:get", "qa/{id}:get", "ql:list"] {
        native(&exec, route, crate::wasm_exec::VerbKind::Function, None, false, echo);
    }
    state_with(exec, true, false)
}

/// Already holds - pins it: the verb GET path (`/act/obj:fn?input=`), unbound and bound, percent-decoded.
async fn c1092_input_query_feeds_the_verb_get_path() {
    let st = echo_state();
    let (s, _, b) = get(&st, "/act/qi:echo?input=hello%20w%C3%B6rld", "").await;
    assert_eq!((s, b.as_str()), (StatusCode::OK, "hello w\u{f6}rld"));
    let (s, _, b) = get(&st, "/act/qi/7:echo?input=bound", "").await;
    assert_eq!((s, b.as_str()), (StatusCode::OK, "bound"));
    let (s, _, b) = get(&st, "/act/qi:echo", "").await;
    assert_eq!((s, b.as_str()), (StatusCode::OK, ""), "no input, no body: empty input");
}

/// Already holds - pins it: the bare-path accessor GET (`:get` on the object, bound and unbound, and `:list`).
async fn c1092_input_query_feeds_the_accessor_get_paths() {
    let st = echo_state();
    for (uri, want) in
        [("/act/qa?input=acc", "acc"), ("/act/qa/9?input=bound-acc", "bound-acc"), ("/act/ql?input=lst", "lst")]
    {
        let (s, _, b) = get(&st, uri, "").await;
        assert_eq!((s, b.as_str()), (StatusCode::OK, want), "{uri}");
    }
}

/// A GET carrying both `?input=` and a body is refused 400 on both paths, never served from either.
async fn c1092_a_get_with_both_input_query_and_body_is_refused() {
    let st = echo_state();
    for uri in ["/act/qi:echo?input=query", "/act/qa?input=query"] {
        let (s, _, b) = get(&st, uri, "body").await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{uri}: {b}");
        assert!(b.contains("invalid-input"), "{uri}: {b}");
    }
}

/// Negative: `?input=` is a FUNCTION's input channel only. It must not be able to feed an ACTION's
/// input (an action is POSTed; a GET of an action route is not a safe invocation). Already holds -
/// pins it.
async fn c1092_input_query_does_not_invoke_an_action_over_get() {
    let exec = WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor");
    let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let r = ran.clone();
    native(&exec, "qact:poke", crate::wasm_exec::VerbKind::Action, None, false, move |ctx| {
        r.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(ctx.input().to_vec())
    });
    let st = state_with(exec, true, false);
    let (s, _, b) = get(&st, "/act/qact:poke?input=x", "").await;
    assert!(!s.is_success(), "GET of an action must not succeed: {s} {b}");
    assert_eq!(ran.load(std::sync::atomic::Ordering::SeqCst), 0, "the action ran over GET");
}

// =========================================================================
// Item 3 -- discovery tags EVERY hook name `role: lifecycle-hook`
// =========================================================================

/// An `onFoo` action is tagged `lifecycle-hook` in discovery (the schema's `^on[A-Z]` branch), while
/// `online` and `onboardUser` stay application verbs (no `role`).
async fn c1092_discovery_tags_every_hook_name_lifecycle_hook() {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("executor");
    for name in ["onFoo", "onCreate", "online", "onboardUser"] {
        native(&exec, &format!("d1092/{{id}}:{name}"), crate::wasm_exec::VerbKind::Action, None, false, |_| {
            Ok(b"{}".to_vec())
        });
    }
    let st = state_with(exec, false, false);
    let (s, _, b) = get(&st, "/.well-known/restact", "").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let doc: Value = serde_json::from_str(&b).expect("discovery json");
    let verbs = doc["verbs"].as_array().expect("verbs");
    let role = |name: &str| -> Value {
        let route = format!("d1092/{{id}}:{name}");
        verbs.iter().find(|e| e["route"] == route.as_str()).unwrap_or_else(|| panic!("{route} in discovery: {b}"))
            ["verb"]["role"]
            .clone()
    };
    assert_eq!(role("onFoo"), json!("lifecycle-hook"));
    assert_eq!(role("onCreate"), json!("lifecycle-hook"));
    assert_ne!(role("online"), json!("lifecycle-hook"));
    assert_ne!(role("onboardUser"), json!("lifecycle-hook"));
}

/// A hook-NAMED function can reach discovery without passing `validate_accessor_kind` (a native
/// registration, or a record reloaded from the store at boot). It must publish as an ordinary
/// application verb: `{kind: function, role: lifecycle-hook}` is outside the schema's
/// lifecycle-hook branch (which requires `kind: action`).
async fn c1092_a_hook_named_function_is_not_tagged_lifecycle_hook() {
    let exec = WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor");
    native(&exec, "f1092/{id}:onFoo", crate::wasm_exec::VerbKind::Function, None, false, |_| Ok(b"{}".to_vec()));
    native(&exec, "f1092/{id}:onBar", crate::wasm_exec::VerbKind::Action, None, false, |_| Ok(b"{}".to_vec()));
    let st = state_with(exec, false, false);
    let (s, _, b) = get(&st, "/.well-known/restact", "").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let doc: Value = serde_json::from_str(&b).expect("discovery json");
    let find = |name: &str| -> Value {
        let route = format!("f1092/{{id}}:{name}");
        doc["verbs"]
            .as_array()
            .expect("verbs")
            .iter()
            .find(|e| e["route"] == route.as_str())
            .unwrap_or_else(|| panic!("{route}: {b}"))["verb"]
            .clone()
    };
    let f = find("onFoo");
    assert_eq!(f["kind"], json!("function"));
    assert!(f.get("role").is_none_or(|r| r != "lifecycle-hook"), "a function is never a lifecycle-hook: {f}");
    assert_eq!(find("onBar")["role"], json!("lifecycle-hook"), "control: the action is");
}

#[tokio::test]
async fn c1092_query_input_and_discovery_hook_roles() {
    crate::tests::test_support::run_async_cases!(
        c1092_input_query_feeds_the_verb_get_path,
        c1092_input_query_feeds_the_accessor_get_paths,
        c1092_a_get_with_both_input_query_and_body_is_refused,
        c1092_input_query_does_not_invoke_an_action_over_get,
        c1092_discovery_tags_every_hook_name_lifecycle_hook,
        c1092_a_hook_named_function_is_not_tagged_lifecycle_hook,
    );
}
