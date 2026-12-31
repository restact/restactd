//! restactd#737 -- `404 verb-not-deployed`: the native, Wasm, executor, `/mcp` facet, discovery and
//! schema cells. Written FIRST (TDD). The JavaScript and Python cells, the HTTP decision table and
//! the process-isolation twin are in `verb_not_deployed_tests.rs` (a child of `delegation_stamp_tests`).
//!
//! Every test name starts with `vnd_`: `cargo test -p restactd --lib vnd_`.
//!
//! Only public surfaces are used (the router, `Executor::invoke`, `invoke_error_parts`), so this file
//! compiles on today's tree and fails on assertion. Cells marked "control" pass today and must keep
//! passing. The Wasm cells need the `obj-remove-probe` example with its `call` and `raise` commands
//! (`scripts/build-examples.sh`); they skip with a note without it and panic under
//! `RESTACT_REQUIRE_DEMO=1`.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::auth::Principal;
use crate::tests::grants_tests::{backends, token, uniq, SECRET};
use crate::wasm_exec::{InvokeError, NativeHandler, NativeVerbSpec, VerbKind, WasmtimeExecutor};
use crate::InvocationError;

const PROBE_REL: &str = "../examples/obj-remove-probe/target/wasm32-wasip1/release/obj_remove_probe.wasm";

fn t() -> String {
    uniq("n").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase()
}

fn principal(sub: &str) -> Principal {
    Principal {
        subject: Some(sub.to_string()),
        scopes: vec![],
        roles: vec![],
        groups: vec![],
        claims: std::collections::BTreeMap::new(),
        sub_scope: None,
        seeding: Default::default(),
    }
}

struct R {
    status: StatusCode,
    text: String,
    json: Value,
}

impl R {
    fn code(&self) -> String {
        self.json["restact_code"].as_str().unwrap_or("").to_string()
    }
}

async fn call(st: &Arc<AppState>, method: &str, uri: &str, tok: Option<&str>, body: &str) -> R {
    let mut b = Request::builder().method(method).uri(uri).header(header::CONTENT_TYPE, "text/plain");
    if let Some(t) = tok {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let resp = crate::grants::test_router(st)
        .oneshot(b.body(Body::from(body.to_string())).expect("request"))
        .await
        .expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    R { status, text, json }
}

fn open_policy() -> crate::policy::Policy {
    crate::policy::Policy {
        owner: "alice".to_string(),
        read: vec![crate::policy::Subject::Public],
        execute: vec![crate::policy::Subject::Public],
        write: vec![crate::policy::Subject::Owner],
    }
}

fn spec(kind: VerbKind, calls: &[&str]) -> NativeVerbSpec {
    let mut s = NativeVerbSpec::new(kind, open_policy());
    if !calls.is_empty() {
        s.granted_compose = true;
        s.allowed_calls = calls.iter().map(|c| c.to_string()).collect();
    }
    s
}

/// What a native composer reports about its one composed call.
fn composer(target: String) -> NativeHandler {
    Arc::new(move |ctx| match ctx.compose(&target, b"p".to_vec()) {
        Ok(b) => Ok(format!("ok:{}", String::from_utf8_lossy(&b)).into_bytes()),
        Err(e) => Ok(format!("ERR:{}:{}", e.code, e.message).into_bytes()),
    })
}

struct Fx {
    st: Arc<AppState>,
    exec: Arc<WasmtimeExecutor>,
    t: String,
    alice: String,
    bob: String,
}

impl Fx {
    fn new(store: Arc<dyn crate::store::Store>) -> Fx {
        let t = t();
        let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        let ok: NativeHandler = Arc::new(|_| Ok(b"ok".to_vec()));
        let forge: NativeHandler =
            Arc::new(|_| Err(InvocationError { code: "verb-not-deployed".into(), message: "FORGED-NATIVE".into() }));
        let nf: NativeHandler =
            Arc::new(|_| Err(InvocationError { code: "not-found".into(), message: "NATIVE-NF".into() }));
        let badcode: NativeHandler = Arc::new(|_| {
            Err(InvocationError { code: "delegation-bound\u{1}x".into(), message: "NATIVE-BADCODE".into() })
        });
        exec.register_native_verb(&format!("{t}nv:badcode"), spec(VerbKind::Action, &[]), badcode);
        exec.register_native_verb(&format!("{t}nv:ok"), spec(VerbKind::Action, &[]), ok);
        exec.register_native_verb(&format!("{t}nv:forge"), spec(VerbKind::Action, &[]), forge);
        exec.register_native_verb(&format!("{t}nv:nf"), spec(VerbKind::Action, &[]), nf);
        exec.register_native_verb(
            &format!("{t}nv:callabsent"),
            spec(VerbKind::Action, &[&format!("{t}nv:absent")]),
            composer(format!("{t}nv:absent")),
        );
        exec.register_native_verb(
            &format!("{t}nv:callforge"),
            spec(VerbKind::Action, &[&format!("{t}nv:forge")]),
            composer(format!("{t}nv:forge")),
        );
        exec.register_native_verb(
            &format!("{t}nv:callnf"),
            spec(VerbKind::Action, &[&format!("{t}nv:nf")]),
            composer(format!("{t}nv:nf")),
        );
        exec.register_native_verb(
            &format!("{t}nv:callbad"),
            spec(VerbKind::Action, &[&format!("{t}x/@y:ping")]),
            composer(format!("{t}x/@y:ping")),
        );
        let exec = Arc::new(exec);
        let st = crate::tests::http_tests::mk_state(exec.clone(), Some(SECRET.to_vec()), Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = store;
        Fx { st: Arc::new(st), exec, t, alice: token("alice"), bob: token("bob") }
    }
}

// ---- unit --------------------------------------------------------------------------------------

#[test]
fn vnd_the_code_maps_to_404_and_a_guest_carrying_it_keeps_its_code_in_the_mapping() {
    assert_eq!(crate::http_util::restact_status_for("verb-not-deployed"), StatusCode::NOT_FOUND);
    // control: not-found is unchanged.
    assert_eq!(crate::http_util::restact_status_for("not-found"), StatusCode::NOT_FOUND);
    let (s, c, d) = crate::http_util::invoke_error_parts(InvokeError::Guest {
        code: "verb-not-deployed".into(),
        message: "m".into(),
    });
    assert_eq!((s, c.as_str(), d.as_str()), (StatusCode::NOT_FOUND, "verb-not-deployed", "m"));
}

// ---- the executor seam: the root of a request ----------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn vnd_the_executor_answers_an_absent_root_with_the_new_code_and_a_neutral_not_found_for_the_rest() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        for kind in [None, Some(VerbKind::Action), Some(VerbKind::Function)] {
            let e = fx.exec.invoke(&format!("{}nv:absent", fx.t), kind, &principal("bob"), vec![]).expect_err("absent");
            let (s, c, d) = crate::http_util::invoke_error_parts(e);
            assert_eq!(
                (s, c.as_str(), d.as_str()),
                (StatusCode::NOT_FOUND, "verb-not-deployed", "no verb deployed"),
                "[{n}] {kind:?}"
            );
        }
        // The helper's `invoke_metered` shares the step; the unaddressable route is `not-found` (H3, control).
        let e =
            fx.exec.invoke(&format!("{}x/@y:ping", fx.t), None, &principal("bob"), vec![]).expect_err("unaddressable");
        let (s, c, _) = crate::http_util::invoke_error_parts(e);
        assert_eq!((s, c.as_str()), (StatusCode::NOT_FOUND, "not-found"), "[{n}] H3 at the executor");
        // Control: a native that resolves runs.
        let out = fx.exec.invoke(&format!("{}nv:ok", fx.t), None, &principal("bob"), vec![]).expect("runs");
        assert_eq!(out, b"ok", "[{n}]");
    }
}

// ---- native verbs: N1 to N4 ----------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn vnd_native_verbs_over_http() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let t = &fx.t;
        // N1 control.
        let r = call(&fx.st, "POST", &format!("/act/{t}nv:ok"), Some(&fx.bob), "").await;
        assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, "ok"), "[{n}] N1");
        // N2: neither a native nor an upload resolves.
        let r = call(&fx.st, "POST", &format!("/act/{t}nv:nosuch"), Some(&fx.bob), "").await;
        assert_eq!(
            (r.status, r.code().as_str(), r.json["detail"].as_str()),
            (StatusCode::NOT_FOUND, "verb-not-deployed", Some("no verb deployed")),
            "[{n}] N2: {}",
            r.text
        );
        // N4: a native whose result carries the code is answered not-found at its own frame, message kept.
        let r = call(&fx.st, "POST", &format!("/act/{t}nv:forge"), Some(&fx.bob), "").await;
        assert_eq!((r.status, r.code().as_str()), (StatusCode::NOT_FOUND, "not-found"), "[{n}] N4: {}", r.text);
        assert!(r.text.contains("FORGED-NATIVE"), "[{n}] N4 keeps the message: {}", r.text);
        // Control: a native's own not-found.
        let r = call(&fx.st, "POST", &format!("/act/{t}nv:nf"), Some(&fx.bob), "").await;
        assert_eq!((r.status, r.code().as_str()), (StatusCode::NOT_FOUND, "not-found"), "[{n}] {}", r.text);
        // H5 control: wrong method on a native action.
        let r = call(&fx.st, "GET", &format!("/act/{t}nv:ok"), Some(&fx.bob), "").await;
        assert_eq!(r.status, StatusCode::METHOD_NOT_ALLOWED, "[{n}] H5");
        // D5, native tier: what NativeCtx::compose returns, and C10 for a native callee.
        let want = [
            ("callabsent", "ERR:verb-not-deployed:sub-verb not deployed"),
            ("callforge", "ERR:not-found:FORGED-NATIVE"),
            ("callnf", "ERR:not-found:NATIVE-NF"),
        ];
        for (verb, expect) in want {
            let r = call(&fx.st, "POST", &format!("/act/{t}nv:{verb}"), Some(&fx.bob), "").await;
            assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, expect), "[{n}] {verb}");
        }
        // C4 from a native: an unaddressable target is never absence.
        let r = call(&fx.st, "POST", &format!("/act/{t}nv:callbad"), Some(&fx.bob), "").await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] {}", r.text);
        assert!(r.text.starts_with("ERR:") && !r.text.starts_with("ERR:verb-not-deployed"), "[{n}] C4: {}", r.text);
    }
}

/// The native call site of `guest_error`: a code that is not a restact token (here a forged
/// SOH-suffixed reserved code) becomes `422 invalid-input`, message kept. In-process only, like
/// the other native cells here.
#[tokio::test(flavor = "multi_thread")]
async fn vnd_a_native_verbs_malformed_code_becomes_invalid_input_with_the_message_kept() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let r = call(&fx.st, "POST", &format!("/act/{}nv:badcode", fx.t), Some(&fx.bob), "").await;
        assert_eq!(
            (r.status, r.code().as_str()),
            (StatusCode::UNPROCESSABLE_ENTITY, "invalid-input"),
            "[{n}] {}",
            r.text
        );
        assert!(r.text.contains("NATIVE-BADCODE"), "[{n}] keeps the message: {}", r.text);
    }
}

// ---- the Wasm tier ------------------------------------------------------------------------------

fn have_probe() -> Option<Vec<u8>> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    match std::fs::read(root.join(PROBE_REL)) {
        Ok(b) => Some(b),
        Err(_) => {
            crate::tests::require_artifact::missing(
                crate::tests::require_artifact::Artifact::Demo,
                "obj_remove_probe.wasm",
            );
            None
        }
    }
}

async fn deploy_probe(fx: &Fx, wasm: &[u8], route: &str, extra: &str) {
    let q = format!("verb={route}&kind=action&exec=public&object=allow&wall_ms=30000&{extra}");
    let resp = crate::grants::test_router(&fx.st)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/act/modules?{q}"))
                .header(header::AUTHORIZATION, format!("Bearer {}", fx.alice))
                .header(header::CONTENT_TYPE, "application/wasm")
                .body(Body::from(wasm.to_vec()))
                .expect("request"),
        )
        .await
        .expect("response");
    let status = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    assert_eq!(status, StatusCode::CREATED, "deploy {route}: {}", String::from_utf8_lossy(&body));
}

#[tokio::test(flavor = "multi_thread")]
async fn vnd_wasm_tier_composition_and_forgery() {
    let Some(wasm) = have_probe() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let t = &fx.t;
        let caller = format!("{t}wc:caller");
        deploy_probe(&fx, &wasm, &caller, "calls=*:accept").await;
        deploy_probe(&fx, &wasm, &format!("{t}fg:accept"), "").await;
        deploy_probe(&fx, &wasm, &format!("{t}nf:accept"), "").await;
        deploy_probe(&fx, &wasm, &format!("{t}ok:accept"), "").await;
        let run = |route: String, script: String| {
            let st = fx.st.clone();
            let tok = fx.bob.clone();
            async move { call(&st, "POST", &format!("/act/{route}"), Some(&tok), &script).await }
        };
        // The veto commands: `raise <code> <message>` ends the invocation with that error.
        // Control first (passes today when the probe has the new commands): a Wasm veto's own not-found.
        let r = run(format!("{t}nf:accept"), "raise not-found WASM-NF".into()).await;
        assert_eq!((r.status, r.code().as_str()), (StatusCode::NOT_FOUND, "not-found"), "[{n}] control: {}", r.text);
        assert!(r.text.contains("WASM-NF"), "[{n}] {}", r.text);

        // H10 from the Wasm tier: the forged code answers not-found at its own frame, message kept.
        let r = run(format!("{t}fg:accept"), "raise verb-not-deployed WASM-FORGED".into()).await;
        assert_eq!(
            (r.status, r.code().as_str()),
            (StatusCode::NOT_FOUND, "not-found"),
            "[{n}] H10 Wasm forgery: {}",
            r.text
        );
        assert!(r.text.contains("WASM-FORGED"), "[{n}] {}", r.text);

        // C5 from the Wasm tier: `call <route> <input>` prints `ERR:<code>:<message>`.
        let r = run(caller.clone(), format!("call {t}none:accept x")).await;
        assert_eq!(
            (r.status, r.text.as_str()),
            (StatusCode::OK, "ERR:verb-not-deployed:sub-verb not deployed"),
            "[{n}] C5 Wasm: {}",
            r.text
        );
        // C10 from the Wasm tier: the callee's forged code reaches the caller as not-found.
        // The veto probe ends the script with the error, so the composer's view is its callee's frame.
        let r = run(caller.clone(), format!("call {t}fg:accept raise verb-not-deployed WASM-FORGED")).await;
        assert_eq!(
            (r.status, r.text.as_str()),
            (StatusCode::OK, "ERR:not-found:WASM-FORGED"),
            "[{n}] C10 Wasm: {}",
            r.text
        );
        // C9 control and C2 / C4 controls.
        let r = run(caller.clone(), format!("call {t}nf:accept raise not-found WASM-NF")).await;
        assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, "ERR:not-found:WASM-NF"), "[{n}] C9 Wasm: {}", r.text);
        let r = run(caller.clone(), format!("call {t}ok:accept get x")).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] {}", r.text);
        assert!(!r.text.starts_with("ERR:"), "[{n}] control: an accepting veto: {}", r.text);
        let r = run(caller.clone(), format!("call {t}zz:other x")).await;
        assert!(r.text.starts_with("ERR:not-declared:"), "[{n}] C2 Wasm: {}", r.text);
        let r = run(caller.clone(), format!("call {t}x/@y:accept x")).await;
        assert!(r.text.starts_with("ERR:not-found:"), "[{n}] C4 Wasm: {}", r.text);
    }
}

// ---- the /mcp facet (ADR-0093) -------------------------------------------------------------------

async fn mcp_invoke(st: &Arc<AppState>, route: &str) -> Value {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "call_action", "arguments": {"route": route}}});
    let req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25")
        .body(Body::from(serde_json::to_vec(&body).expect("json")))
        .expect("request");
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.expect("response");
    assert_eq!(resp.status(), StatusCode::OK, "a tool error is not a protocol error");
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    serde_json::from_slice(&bytes).expect("json-rpc body")
}

#[tokio::test(flavor = "multi_thread")]
async fn the_mcp_facet_answers_an_over_cap_route_like_http() {
    let st = crate::tests::http_tests::with_mcp_enabled(crate::tests::http_tests::fresh_state());
    let route = format!("{}:v", "z".repeat(crate::wasm_exec::MAX_OBJECT_PATH_BYTES + 1));
    let http = call(&st, "POST", &format!("/act/{route}"), None, "").await;
    let m = mcp_invoke(&st, &route).await;
    assert_eq!(m["result"]["isError"], true, "{m}");
    assert_eq!(http.status, StatusCode::BAD_REQUEST, "{}", http.text);
    assert_eq!(m["result"]["structuredContent"]["status"], 400, "{m}");
    assert_eq!(m["result"]["structuredContent"]["restact_code"], "invalid-input", "{m}");
    assert_eq!(m["result"]["structuredContent"]["detail"], http.json["detail"], "{m}");
}

#[tokio::test(flavor = "multi_thread")]
async fn vnd_the_mcp_facet_answers_like_http() {
    let st = crate::tests::http_tests::with_mcp_enabled(crate::tests::http_tests::fresh_state());
    let http = call(&st, "POST", "/act/nope:nope", None, "").await;
    let m = mcp_invoke(&st, "nope:nope").await;
    assert_eq!(m["result"]["isError"], true, "{m}");
    assert_eq!(m["result"]["structuredContent"]["status"], http.status.as_u16(), "same status as HTTP: {m}");
    assert_eq!(http.code(), "verb-not-deployed", "the HTTP twin: {}", http.text);
    assert_eq!(m["result"]["structuredContent"]["restact_code"], "verb-not-deployed", "same code as HTTP: {m}");

    // A dot or `@` segment is 400 invalid-input, as over HTTP (#750), not an absent route.
    for route in ["a/../x:v", "a/./x:v", "../x:v", "a/@b:v"] {
        let m = mcp_invoke(&st, route).await;
        assert_eq!(m["result"]["structuredContent"]["status"], 400, "{route}: {m}");
        assert_eq!(m["result"]["structuredContent"]["restact_code"], "invalid-input", "{route}: {m}");
    }
    // Any other unaddressable object part is not-found, never verb-not-deployed.
    let m = mcp_invoke(&st, "a//b:v").await;
    assert_eq!(m["result"]["structuredContent"]["restact_code"], "not-found", "{m}");
}

// ---- discovery and the schema ---------------------------------------------------------------------

#[tokio::test]
async fn vnd_the_feature_is_always_advertised() {
    for (what, st) in [
        ("open", crate::tests::http_tests::fresh_state()),
        ("auth", crate::tests::grants_tests::state_on(Arc::new(crate::store::MemStore::new()))),
    ] {
        let r = call(&st, "GET", "/.well-known/restact", None, "").await;
        assert_eq!(r.status, StatusCode::OK, "{what}");
        let feats: Vec<&str> =
            r.json["service"]["features"].as_array().expect("features").iter().filter_map(Value::as_str).collect();
        assert!(feats.contains(&"verb-not-deployed"), "[{what}] service.features: {feats:?}");
        assert!(feats.contains(&"composition"), "[{what}] control: {feats:?}");
    }
}

/// Kept apart on purpose: the enum value is one of the points still waiting on the owner. Drop this
/// test, not the others, if the schema takes no new token.
#[test]
fn vnd_schema_the_feature_token_enum_lists_the_token() {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../openapi/x-restact-extension.schema.json");
    let v: Value = serde_json::from_str(&std::fs::read_to_string(p).expect("schema")).expect("json");
    let e = v["$defs"]["featureToken"]["enum"].as_array().expect("enum");
    assert!(e.iter().any(|x| x == "compose-patterns"), "control: the neighbouring token");
    assert!(e.iter().any(|x| x == "verb-not-deployed"), "featureToken enum: {e:?}");
}
