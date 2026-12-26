//! HTTP-shaped verbs at the edge (ADR-0161 D14, D21): the `:verb` route answers with the verb's own
//! status, header fields and body, and an `Idempotency-Key` claim follows the execution's outcome.
//!
//! The verb is `examples/http-probe` (ops are a JSON array, see `http_response_tests`), installed straight
//! into the registry and the pre-instantiation cache as `http_response_tests` does, because deploy still
//! refuses the `request` and `response` imports. Every cell then drives the router the way a client does,
//! with the switch on. A cell that holds
//! something parks a frame in a native gate the probe composes, and asserts the gate was reached, so a
//! changed route cannot turn it into a vacuous pass.
//!
//! The backends are the executor's store (Mem, Fs and PostgreSQL when `RESTACT_DATABASE_URL` is set);
//! the host's idempotency table is the in-process one here. The process-isolation and PostgreSQL
//! `Idempotency-Key` legs, and the killed-worker cells, are `scripts/http-verbs-test.sh`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::http_probe::probe_bytes;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use super::*;
use crate::app_state::AppState;
use crate::http_verb::{HttpDecl, HttpVerbsConfig, Redirects};
use crate::store::{Attrs, Store};
use crate::tests::grants_tests::{backends, token, uniq, SECRET};

const SHA: &str = "http-edge-test:probe";
const DEADLINE: Duration = Duration::from_secs(10);
// A cell parks a frame at the gate while it does other work; a wall the hold can pass ends the frame as Timeout
// on a loaded runner, so the cells' own wall is far above any hold.
const WALL_MS: u64 = 60_000;

struct Edge {
    st: Arc<AppState>,
    exec: Arc<WasmtimeExecutor>,
    store: Arc<dyn Store>,
}

#[derive(Debug)]
struct R {
    status: StatusCode,
    headers: HeaderMap,
    text: String,
    json: Value,
}

impl R {
    fn h(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }
}

/// A host over `store` with the HTTP-verb switch on and `origins` as the listed redirect origins.
fn edge_on(store: Arc<dyn Store>, origins: &[&str]) -> Edge {
    let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    let (component, _census) =
        crate::compile_cache::load_component(None, &exec.ctx.engine, &probe_bytes()).expect("the probe is a component");
    let ip = exec.ctx.linker.instantiate_pre(&component).expect("the host defines every import the probe uses");
    let pre: VerbPre =
        Arc::new(PluginObjectComposeEventLlmHttpHandlerPre::new(ip).expect("the probe implements the verb world"));
    exec.ctx.pre_cache.lock_safe().insert(SHA, pre, 0, &super::pre_cache::Key::Host);
    let exec = Arc::new(exec);
    let st = crate::tests::http_tests::mk_state(exec.clone(), Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store.clone();
    st.http_verbs = Some(HttpVerbsConfig::for_test(&[], origins, false));
    let st = Arc::new(st);
    crate::discovery::refresh_advertised_features(&st);
    Edge { st, exec, store }
}

fn edge() -> Edge {
    edge_on(Arc::new(crate::store::MemStore::new()), &[])
}

fn enc(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

async fn send(e: &Edge, method: &str, uri: &str, who: &str, extra: &[(&str, &str)], ct: &str, body: Vec<u8>) -> R {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, ct)
        .header(header::AUTHORIZATION, format!("Bearer {}", token(who)));
    for (k, v) in extra {
        b = b.header(*k, *v);
    }
    let resp = crate::build_router(e.st.clone(), Vec::new())
        .oneshot(b.body(Body::from(body)).expect("request"))
        .await
        .expect("response");
    let (status, headers) = (resp.status(), resp.headers().clone());
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    R { status, headers, text, json }
}

/// Register the probe as `route` (a verb of `kind`), an HTTP verb. `extra` is the deploy query a client
/// would send: `redirects=`, `http_produces=` and `calls=` are read, the rest is the fixture's own.
async fn deploy(e: &Edge, route: &str, kind: &str, extra: &str) {
    let (mut redirects, mut produces, mut calls) = (Redirects::None, Vec::new(), Vec::new());
    for kv in extra.split('&').filter(|s| !s.is_empty()) {
        let (k, v) = kv.split_once('=').expect("key=value");
        match k {
            "redirects" => {
                redirects = if v == "same-origin" { Redirects::SameOrigin } else { Redirects::ListedOrigins }
            }
            "http_produces" => produces = v.split(',').map(str::to_string).collect(),
            "calls" => calls = v.split(',').map(str::to_string).collect(),
            other => panic!("unknown fixture parameter {other}"),
        }
    }
    let (object, verb) = route.split_once(':').expect("object:verb");
    e.exec.ctx.registry.insert(
        object,
        verb,
        DeployedVerb {
            call_owners: Default::default(),
            declared: Default::default(),
            owner_authored: false,
            code_writer: crate::registry::CodeWriter::NotOwner,
            anonymous_code: false,
            sha256: SHA.to_string(),
            kind: if kind == "action" { VerbKind::Action } else { VerbKind::Function },
            limits: Limits { wall_clock_ms: WALL_MS, ..Limits::default() },
            imports: [
                "rest-act:plugin/request@0.1.0",
                "rest-act:plugin/response@0.1.0",
                "rest-act:plugin/object@0.1.0",
                "rest-act:plugin/compose@0.1.0",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
            allowed_calls: calls.into_iter().collect(),
            action_calls: Default::default(),
            policy: Policy::default_for("alice"),
            granted_compose: true,
            granted_data: true,
            granted_event: false,
            granted_llm: false,
            source_media_type: "application/wasm".into(),
            source_sha256: None,
            produces: None,
            description: None,
            requires: Vec::new(),
            http: Some(HttpDecl {
                request_query: Vec::new(),
                request_query_any: false,
                request_headers: Vec::new(),
                produces,
                redirects,
                verify: None,
            }),
            schemas: Default::default(),
            data_properties: vec![],
            runs_as_owner: false,
            invoker_grant: false,
            invoker_via: Vec::new(),
            elevated: None,
            paused: false,
            code_fault: None,
            native: None,
        },
    );
}

fn ops(v: &[Value]) -> Vec<u8> {
    serde_json::to_vec(v).unwrap()
}

fn status(v: u16) -> Value {
    json!({"op": "set-status", "value": v})
}
fn hdr(n: &str, v: &str) -> Value {
    json!({"op": "set-header", "name": n, "value": v})
}
fn ctype(v: &str) -> Value {
    json!({"op": "set-content-type", "value": v})
}
fn body(v: &str) -> Value {
    json!({"op": "body", "value": v})
}
fn set(v: &str) -> Value {
    json!({"op": "set", "value": v})
}
fn compose(route: &str) -> Value {
    json!({"op": "compose", "route": route, "input": ""})
}

/// GET a function; its ops ride in `?input=`.
async fn get(e: &Edge, route: &str, script: &[Value], extra: &[(&str, &str)]) -> R {
    let input = String::from_utf8(ops(script)).unwrap();
    send(e, "GET", &format!("/act/{route}?input={}", enc(&input)), "alice", extra, "application/json", Vec::new()).await
}

async fn post(e: &Edge, route: &str, who: &str, script: &[Value], extra: &[(&str, &str)]) -> R {
    send(e, "POST", &format!("/act/{route}"), who, extra, "application/json", ops(script)).await
}

fn value_of(e: &Edge, path: &str) -> Option<String> {
    e.store.get_attrs(path).unwrap_or_default().get("value").and_then(|v| v.as_str().map(str::to_string))
}

fn seed(e: &Edge, path: &str) {
    let who = Principal { subject: Some("alice".into()), ..Default::default() };
    e.exec.object_put(path, &who, Attrs::new(), None).unwrap_or_else(|er| panic!("seed {path}: {er:?}"));
}

/// A native function that reports it was reached and waits to be released.
struct Gate {
    reached: mpsc::Receiver<()>,
    release: mpsc::Sender<()>,
}

fn gate(e: &Edge, route: &str) -> Gate {
    let (reached_tx, reached) = mpsc::channel();
    let (release, release_rx) = mpsc::channel::<()>();
    let (reached_tx, release_rx) = (std::sync::Mutex::new(reached_tx), std::sync::Mutex::new(release_rx));
    let object = route.split(':').next().unwrap();
    seed(e, object);
    let mut spec = NativeVerbSpec::new(VerbKind::Function, Policy::owner_only("alice"));
    spec.limits.wall_clock_ms = WALL_MS;
    e.exec.register_native_verb(
        route,
        spec,
        Arc::new(move |_ctx: &mut NativeCtx| {
            reached_tx.lock().unwrap().send(()).ok();
            // The 20 s bound keeps a broken test from hanging.
            release_rx.lock().unwrap().recv_timeout(Duration::from_secs(20)).ok();
            Ok(b"gate".to_vec())
        }),
    );
    Gate { reached, release }
}

// ---- the verb's own status, header fields and body ----------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn an_action_answers_201_with_its_location_and_no_store() {
    let e = edge();
    let route = format!("{}/m:run", uniq("t7"));
    deploy(&e, &route, "action", "&redirects=same-origin").await;
    let r = post(&e, &route, "alice", &[status(201), hdr("Location", "/a/b"), body("made")], &[]).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    assert_eq!(r.h("location"), Some("/a/b"));
    assert_eq!(r.text, "made");
    assert_eq!(r.h("cache-control"), Some("no-store"), "an action is never cached");
    assert!(r.h("etag").is_none(), "an action has no validator");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_function_answers_302_under_same_origin_and_keeps_private_no_cache() {
    let e = edge();
    let route = format!("{}/m:go", uniq("t7"));
    deploy(&e, &route, "function", "&redirects=same-origin").await;
    let r = get(&e, &route, &[status(302), hdr("Location", "/a/b"), hdr("Cache-Control", "no-store")], &[]).await;
    assert_eq!(r.status, StatusCode::FOUND, "{}", r.text);
    assert_eq!(r.h("location"), Some("/a/b"));
    let cc = r.h("cache-control").unwrap_or("");
    for d in ["private", "no-cache", "no-store"] {
        assert!(cc.contains(d), "a function's Cache-Control holds {d} and the verb's directive: {cc}");
    }
    assert!(r.h("vary").unwrap_or("").to_ascii_lowercase().contains("authorization"), "Vary: Authorization");
    assert!(r.h("etag").is_none(), "a validator belongs to a 200 only");
}

/// The listed origin's `Location` is accepted, an unlisted one is refused, and the same-origin grant
/// refuses both: the operator's list reaches the frame's rules.
#[tokio::test(flavor = "multi_thread")]
async fn a_listed_origins_location_is_accepted_and_an_unlisted_one_refused() {
    let e = edge_on(Arc::new(crate::store::MemStore::new()), &["https://ok.example"]);
    let listed = format!("{}/m:listed", uniq("t7"));
    let same = format!("{}/m:same", uniq("t7"));
    deploy(&e, &listed, "function", "&redirects=listed-origins").await;
    deploy(&e, &same, "function", "&redirects=same-origin").await;

    let r = get(&e, &listed, &[status(302), hdr("Location", "https://ok.example/x")], &[]).await;
    assert_eq!(r.status, StatusCode::FOUND, "a listed origin: {}", r.text);
    assert_eq!(r.h("location"), Some("https://ok.example/x"));

    let r = get(&e, &listed, &[status(302), hdr("Location", "https://evil.example/x")], &[]).await;
    assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "an unlisted origin: {}", r.text);
    assert_eq!(r.json["restact_code"], "invalid-verb-response", "{}", r.text);
    assert!(r.h("location").is_none(), "a refused response carries no Location");

    let r = get(&e, &same, &[status(302), hdr("Location", "https://ok.example/x")], &[]).await;
    assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "same-origin refuses a listed origin: {}", r.text);
    assert_eq!(r.json["restact_code"], "invalid-verb-response", "{}", r.text);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_404_from_the_verb_carries_its_body_and_no_etag() {
    let e = edge();
    let route = format!("{}/m:gone", uniq("t7"));
    deploy(&e, &route, "function", "").await;
    let r = get(&e, &route, &[status(404), body("no such thing")], &[]).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.text);
    assert_eq!(r.text, "no such thing", "the verb's body, not a problem document");
    assert!(r.h("etag").is_none(), "an ETag is emitted for a 200 only");
}

#[tokio::test(flavor = "multi_thread")]
async fn if_none_match_on_a_200_gives_304_and_is_ignored_on_any_other_status() {
    let e = edge();
    let ok = format!("{}/m:ok", uniq("t7"));
    let gone = format!("{}/m:gone", uniq("t7"));
    deploy(&e, &ok, "function", "").await;
    deploy(&e, &gone, "function", "").await;

    let first = get(&e, &ok, &[body("hello")], &[]).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text);
    let tag = first.h("etag").expect("a 200 carries an ETag").to_string();
    let again = get(&e, &ok, &[body("hello")], &[("if-none-match", &tag)]).await;
    assert_eq!(again.status, StatusCode::NOT_MODIFIED, "{}", again.text);
    assert_eq!(again.h("etag"), Some(tag.as_str()));
    assert!(again.text.is_empty(), "a 304 has no body");
    let stale = get(&e, &ok, &[body("hello")], &[("if-match", "\"other\"")]).await;
    assert_eq!(stale.status, StatusCode::PRECONDITION_FAILED, "If-Match is evaluated on a 200: {}", stale.text);

    let r = get(&e, &gone, &[status(404), body("gone")], &[("if-none-match", "*")]).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "If-None-Match is ignored off a 200: {}", r.text);
    assert_eq!(r.text, "gone");
    let r = get(&e, &gone, &[status(404), body("gone")], &[("if-match", "\"other\"")]).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "If-Match is ignored off a 200: {}", r.text);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_etag_covers_the_content_language_and_is_framed() {
    let e = edge();
    let route = format!("{}/m:tag", uniq("t7"));
    deploy(&e, &route, "function", "").await;
    let tag =
        |r: &R| r.h("etag").unwrap_or_else(|| panic!("a 200 carries an ETag: {} {}", r.status, r.text)).to_string();

    let fr = get(&e, &route, &[hdr("Content-Language", "fr"), body("same body")], &[]).await;
    let de = get(&e, &route, &[hdr("Content-Language", "de"), body("same body")], &[]).await;
    let fr2 = get(&e, &route, &[hdr("Content-Language", "fr"), body("same body")], &[]).await;
    assert_ne!(tag(&fr), tag(&de), "the same body under another Content-Language is another representation");
    assert_eq!(tag(&fr), tag(&fr2), "control: the same tuple gives the same tag");

    // "eng"+"lish" and "en"+"glish" concatenate alike; the length prefixes keep them apart.
    let a = get(&e, &route, &[hdr("Content-Language", "eng"), body("lish")], &[]).await;
    let b = get(&e, &route, &[hdr("Content-Language", "en"), body("glish")], &[]).await;
    assert_ne!(tag(&a), tag(&b), "the tuple is length-prefixed, not concatenated");
}

#[tokio::test(flavor = "multi_thread")]
async fn html_stays_inline_and_svg_set_inline_becomes_an_attachment_with_its_filename() {
    let e = edge();
    let route = format!("{}/m:page", uniq("t7"));
    deploy(&e, &route, "function", "&http_produces=text/html,image/svg+xml").await;

    let page = get(
        &e,
        &route,
        &[ctype("text/html"), hdr("Content-Disposition", "inline; filename=\"p.html\""), body("<p>x</p>")],
        &[],
    )
    .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.text);
    assert_eq!(
        page.h("content-disposition"),
        Some("inline; filename=\"p.html\""),
        "html is the one script-capable type kept inline"
    );

    let svg = get(
        &e,
        &route,
        &[ctype("image/svg+xml"), hdr("Content-Disposition", "inline; filename=\"logo.svg\""), body("<svg/>")],
        &[],
    )
    .await;
    assert_eq!(svg.status, StatusCode::OK, "{}", svg.text);
    assert_eq!(
        svg.h("content-disposition"),
        Some("attachment; filename=\"logo.svg\""),
        "forced to attachment, the file name kept"
    );
    // Hardening runs last, so the headers it sets are on a verb-built response too.
    assert_eq!(svg.h("x-content-type-options"), Some("nosniff"));
    assert!(svg.h("content-security-policy").is_some(), "the strict CSP is on the response");
}

#[tokio::test(flavor = "multi_thread")]
async fn respond_async_is_ignored_for_an_http_verb() {
    let e = edge();
    let route = format!("{}/m:run", uniq("t7"));
    deploy(&e, &route, "action", "&redirects=same-origin").await;
    let r = post(
        &e,
        &route,
        "alice",
        &[status(201), hdr("Location", "/made/1"), body("made")],
        &[("prefer", "respond-async")],
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "the verb's own response, not 202: {}", r.text);
    assert_eq!(r.h("location"), Some("/made/1"), "the verb's Location, not an operation resource");
    assert_eq!(r.text, "made");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_cors_layer_exposes_content_disposition() {
    let layer = crate::server::middleware::cors_layer(
        &crate::origin_guard::CorsOrigins::parse(Some("http://localhost:8090")),
        None,
        crate::auth::TrustedHeaders::default(),
        None,
        &crate::tests::cors_registry_tests::every_token(),
        &Default::default(),
    )
    .expect("CORS on");
    let app = axum::Router::new().route("/act", axum::routing::get(|| async { "ok" })).layer(layer);
    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/act")
                .header(header::ORIGIN, "http://localhost:8090")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let exposed = resp
        .headers()
        .get(header::ACCESS_CONTROL_EXPOSE_HEADERS)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    assert!(
        exposed.contains("location") && exposed.contains("etag"),
        "control: the layer exposes headers at all: {exposed}"
    );
    assert!(
        exposed.contains("content-disposition"),
        "a browser reads the file name off an HTTP verb's response: {exposed}"
    );
}

// ---- Idempotency-Key ----------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn an_idempotent_replay_returns_the_original_status_and_headers_to_that_caller_only() {
    for be in backends() {
        let e = edge_on(be.store.clone(), &[]);
        let route = format!("{}/m:run", uniq("t7"));
        let obj = route.split(':').next().unwrap().to_string();
        deploy(&e, &route, "action", "").await;
        seed(&e, &obj);

        let first = post(
            &e,
            &route,
            "alice",
            &[set("v1"), status(201), hdr("Content-Language", "fr"), body("first")],
            &[("idempotency-key", "k1")],
        )
        .await;
        assert_eq!(first.status, StatusCode::CREATED, "[{}] {}", be.name, first.text);
        // A replay answers whatever the second request asked for; only the stored response may come back.
        let again =
            post(&e, &route, "alice", &[set("v2"), status(200), body("second")], &[("idempotency-key", "k1")]).await;
        assert_eq!(again.status, StatusCode::CREATED, "[{}] the original status: {}", be.name, again.text);
        assert_eq!(again.h("content-language"), Some("fr"), "[{}] the original header fields", be.name);
        assert_eq!(again.text, "first", "[{}] the original body", be.name);
        assert_eq!(value_of(&e, &obj).as_deref(), Some("v1"), "[{}] the replay ran no code", be.name);

        // The claim is scoped to the principal: bob's use of the same key is his own run.
        let bob = post(&e, &route, "bob", &[status(202), body("bob's")], &[("idempotency-key", "k1")]).await;
        assert_eq!(
            (bob.status, bob.text.as_str()),
            (StatusCode::ACCEPTED, "bob's"),
            "[{}] another principal never replays alice's",
            be.name
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_4xx_result_is_not_replayed_and_the_second_call_runs() {
    let e = edge();
    let route = format!("{}/m:run", uniq("t7"));
    deploy(&e, &route, "action", "").await;
    for (i, code) in [400u16, 409, 422].into_iter().enumerate() {
        let key = format!("k-{i}");
        let first = post(&e, &route, "alice", &[status(code), body("refused")], &[("idempotency-key", &key)]).await;
        assert_eq!(first.status.as_u16(), code, "{}", first.text);
        assert_eq!(first.text, "refused", "the verb's own body");
        let second = post(&e, &route, "alice", &[status(201), body("ran")], &[("idempotency-key", &key)]).await;
        assert_eq!(
            (second.status, second.text.as_str()),
            (StatusCode::CREATED, "ran"),
            "a {code} released the claim, so the second call ran: {}",
            second.text
        );
    }
}

/// A stored envelope without the format byte is not a v2 envelope: it is refused as unreadable, never
/// served as a response.
#[tokio::test(flavor = "multi_thread")]
async fn an_envelope_without_the_format_byte_is_not_read_as_v2() {
    let e = edge();
    let route = format!("{}/m:run", uniq("t7"));
    deploy(&e, &route, "action", "").await;
    let seeded = [
        ("legacy", [&[0u8, 0, 0, 0][..], b"stale"].concat()),
        ("legacy with a type", [&[0u8, 0, 0, 10][..], b"text/plain", b"stale"].concat()),
        ("json shaped", br#"{"status":201,"headers":[["content-language","fr"]],"body":"stale"}"#.to_vec()),
    ];
    for (name, bytes) in seeded {
        let key = format!("k-{}", name.replace(' ', "-"));
        let ck = format!("alice\u{0}{route}\u{0}{key}");
        assert!(
            matches!(e.st.shared.idem_claim(&ck), crate::shared_state::IdemOutcome::Claimed),
            "{name}: setup claims the key"
        );
        e.st.shared.idem_commit(&ck, bytes);
        let r = post(&e, &route, "alice", &[status(201), body("ran")], &[("idempotency-key", &key)]).await;
        assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "{name}: {}", r.text);
        assert!(!r.text.contains("stale"), "{name}: the stored bytes are never served: {}", r.text);
        assert!(r.h("content-language").is_none(), "{name}: no header is read out of it");
    }
}

/// The claim lives in the blocking closure: a client that disconnects mid-run and resends is refused
/// while the verb still runs, and once it has committed the resend gets the stored response. Exactly one
/// write persists.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_disconnected_keyed_request_keeps_its_claim_and_the_commit_is_replayed() {
    for be in backends() {
        let e = edge_on(be.store.clone(), &[]);
        let u = uniq("t7");
        let (route, gate_route) = (format!("{u}/m:run"), format!("{u}-g/x:wait"));
        let obj = format!("{u}/m");
        let g = gate(&e, &gate_route);
        deploy(&e, &route, "action", &format!("&calls={gate_route}")).await;
        seed(&e, &obj);

        let slow = vec![set("v1"), compose(&gate_route), status(201), hdr("Content-Language", "fr"), body("done")];
        let e2 = Edge { st: e.st.clone(), exec: e.exec.clone(), store: e.store.clone() };
        let (route2, slow2) = (route.clone(), slow.clone());
        let h = tokio::spawn(async move { post(&e2, &route2, "alice", &slow2, &[("idempotency-key", "kd")]).await });
        let reached = g.reached;
        tokio::task::spawn_blocking(move || reached.recv_timeout(DEADLINE))
            .await
            .unwrap()
            .unwrap_or_else(|_| panic!("[{}] the verb never reached the gate", be.name));
        h.abort();
        assert!(h.await.unwrap_err().is_cancelled(), "[{}] the first request is dropped while its verb runs", be.name);

        let during =
            post(&e, &route, "alice", &[set("v2"), status(200), body("second")], &[("idempotency-key", "kd")]).await;
        assert_eq!(during.status, StatusCode::CONFLICT, "[{}] a resend during the run: {}", be.name, during.text);
        assert_eq!(during.json["restact_code"], "request-in-flight", "[{}] {}", be.name, during.text);

        g.release.send(()).ok();
        let t = Instant::now();
        let settled = loop {
            let r = post(&e, &route, "alice", &[set("v2"), status(200), body("second")], &[("idempotency-key", "kd")])
                .await;
            if r.status != StatusCode::CONFLICT {
                break r;
            }
            assert!(t.elapsed() < DEADLINE, "[{}] the key never settled", be.name);
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert_eq!(settled.status, StatusCode::CREATED, "[{}] the stored response: {}", be.name, settled.text);
        assert_eq!(settled.h("content-language"), Some("fr"), "[{}]", be.name);
        // The probe appends the composed gate's output ("gate") before its own body.
        assert_eq!(settled.text, "gatedone", "[{}]", be.name);
        assert_eq!(value_of(&e, &obj).as_deref(), Some("v1"), "[{}] exactly one write persisted", be.name);
    }
}
