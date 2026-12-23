//! A function path serves `HEAD` as its `GET` without the body (RFC 9110 9.3.2), so `OPTIONS` and a `405` there
//! name it in `Allow`; an action path serves `POST` only.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::http_verb::HttpVerbsConfig;
use crate::policy::Policy;
use crate::store::MemStore;
use crate::tests::http_tests::mk_state;
use crate::tests::require_artifact::{missing, Artifact};
use crate::wasm_exec::{NativeHandler, NativeVerbSpec, VerbKind, WasmtimeExecutor};

async fn send(st: &Arc<AppState>, method: &str, uri: &str, ct: &str, body: &[u8]) -> (StatusCode, HeaderMap, Vec<u8>) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, ct)
        .body(Body::from(body.to_vec()))
        .unwrap();
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.unwrap();
    let (parts, body) = resp.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    (parts.status, parts.headers, bytes.to_vec())
}

async fn deploy(st: &Arc<AppState>, query: &str, ct: &str, code: &[u8]) {
    let (s, _, b) = send(st, "POST", &format!("/act/modules?{query}&wall_ms=30000"), ct, code).await;
    assert_eq!(s, StatusCode::CREATED, "deploy {query}: {}", String::from_utf8_lossy(&b));
}

fn built(rel: &str, what: Artifact) -> Option<String> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    if p.exists() {
        return Some(p.to_string_lossy().into_owned());
    }
    missing(what, rel);
    None
}

/// A state with a native function and a native action.
fn state_with_natives() -> Arc<AppState> {
    let exec = WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor");
    for (route, kind) in [("nat:fn", VerbKind::Function), ("nat:act", VerbKind::Action)] {
        let handler: NativeHandler = Arc::new(|_ctx| Ok(b"native".to_vec()));
        exec.register_native_verb(route, NativeVerbSpec::new(kind, Policy::default_for("anonymous")), handler);
    }
    mk_state(Arc::new(exec), None, Default::default())
}

/// `OPTIONS` and a `405` carry `allow`, and each method it names except `OPTIONS` is served.
async fn assert_allow(st: &Arc<AppState>, route: &str, allow: &str) {
    let uri = format!("/act/{route}");
    let (s, h, _) = send(st, "OPTIONS", &uri, "text/plain", b"").await;
    assert_eq!(s, StatusCode::NO_CONTENT, "OPTIONS {route}");
    assert_eq!(h[header::ALLOW], allow, "OPTIONS {route}");
    let wrong = if allow.contains("POST") { "GET" } else { "POST" };
    for method in [wrong, "PUT", "PATCH", "DELETE"] {
        let (s, h, _) = send(st, method, &uri, "text/plain", b"").await;
        assert_eq!(s, StatusCode::METHOD_NOT_ALLOWED, "{method} {route}");
        assert_eq!(h.get(header::ALLOW).and_then(|v| v.to_str().ok()), Some(allow), "{method} {route}");
    }
}

/// `HEAD` answers the `GET`'s status and representation headers with no body.
async fn assert_head_is_get(st: &Arc<AppState>, route: &str) {
    let uri = format!("/act/{route}?input=echo%20hi");
    let (gs, gh, gb) = send(st, "GET", &uri, "text/plain", b"").await;
    assert_eq!(gs, StatusCode::OK, "GET {route}: {}", String::from_utf8_lossy(&gb));
    assert!(!gb.is_empty(), "GET {route} answered an empty body, so the comparison says nothing");
    let (hs, hh, hb) = send(st, "HEAD", &uri, "text/plain", b"").await;
    assert_eq!(hs, gs, "HEAD {route}");
    assert!(hb.is_empty(), "HEAD {route} sent a body");
    assert_eq!(hh[header::CONTENT_LENGTH], gb.len().to_string(), "HEAD {route}");
    for name in [header::CONTENT_TYPE, header::ETAG, header::CACHE_CONTROL, header::VARY] {
        assert_eq!(hh.get(&name), gh.get(&name), "HEAD {route}: {name}");
    }
}

#[tokio::test]
async fn a_native_function_path_names_and_serves_head() {
    let st = state_with_natives();
    assert_head_is_get(&st, "nat:fn").await;
    assert_allow(&st, "nat:fn", "GET, HEAD, OPTIONS").await;
    assert_allow(&st, "nat:act", "POST, OPTIONS").await;
}

#[tokio::test]
async fn a_component_function_path_names_and_serves_head() {
    let Some(demo) = built("../examples/demo/target/wasm32-wasip1/release/demo.wasm", Artifact::Demo) else { return };
    let demo = std::fs::read(demo).unwrap();
    let st = state_with_natives();
    deploy(&st, "verb=wasm:fn&kind=function", "application/wasm", &demo).await;
    deploy(&st, "verb=wasm:act&kind=action", "application/wasm", &demo).await;
    assert_head_is_get(&st, "wasm:fn").await;
    assert_allow(&st, "wasm:fn", "GET, HEAD, OPTIONS").await;
    assert_allow(&st, "wasm:act", "POST, OPTIONS").await;
}

#[tokio::test]
async fn a_javascript_function_path_names_and_serves_head() {
    let rel = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";
    let Some(js) = built(rel, Artifact::Js) else { return };
    let st = state_with_natives();
    crate::bootstrap::bootstrap_js_runner(&st, &js);
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.http_verbs = Some(HttpVerbsConfig::for_test(&[], &[], false));
    let st = Arc::new(st);
    crate::discovery::refresh_advertised_features(&st);
    let plain = br#"function invoke(i){ return "js"; }"#;
    deploy(&st, "verb=js:fn&kind=function&lang=text/javascript", "text/javascript", plain).await;
    // An HTTP-shaped function: the verb writes its own response.
    let shaped = br#"function handle(i){ return {status: 200, body: "m=" + request.method()}; }"#;
    deploy(&st, "verb=http:fn&kind=function&http=true&lang=text/javascript", "text/javascript", shaped).await;
    assert_head_is_get(&st, "js:fn").await;
    assert_head_is_get(&st, "http:fn").await;
    assert_allow(&st, "js:fn", "GET, HEAD, OPTIONS").await;
    assert_allow(&st, "http:fn", "GET, HEAD, OPTIONS").await;
}

#[tokio::test]
async fn a_python_function_path_names_and_serves_head() {
    let rel = "../examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm";
    let Some(py) = built(rel, Artifact::Py) else { return };
    let st = state_with_natives();
    crate::bootstrap::bootstrap_py_runner(&st, &py);
    let src = b"def invoke(i):\n    return 'py'\n";
    deploy(&st, "verb=py:fn&kind=function&lang=text/x-python", "text/x-python", src).await;
    assert_head_is_get(&st, "py:fn").await;
    assert_allow(&st, "py:fn", "GET, HEAD, OPTIONS").await;
}
