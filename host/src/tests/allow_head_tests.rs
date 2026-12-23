//! A function path and a bare object path serve `HEAD` as their `GET` without the body (RFC 9110 9.3.2), so
//! `OPTIONS` and a `405` there name it in `Allow`; an action path serves `POST` only. A `204` carries no
//! `Content-Length` (RFC 9110 8.6), and a `304` none but the `200`'s.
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

/// A state whose objects have the given accessors, natively registered at `acc/{id}` and `sec/{id}`; `sec` is the
/// secrets mount.
fn state_with_accessors(accessors: &[(&str, VerbKind)]) -> Arc<AppState> {
    let exec = WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor");
    for (name, kind) in accessors {
        for object in ["acc/{id}", "sec/{id}"] {
            let handler: NativeHandler = Arc::new(|_ctx| Ok(b"native".to_vec()));
            let spec = NativeVerbSpec::new(*kind, Policy::default_for("anonymous"));
            exec.register_native_verb(&format!("{object}:{name}"), spec, handler);
        }
    }
    let mut st = mk_state(Arc::new(exec), None, Default::default());
    Arc::get_mut(&mut st).expect("sole owner").secrets_mount = Some("sec/{id}".to_string());
    st
}

/// `OPTIONS` and the `405` to each of `refused` name the same methods, with `HEAD` right after `GET`.
async fn assert_object_allow(st: &Arc<AppState>, path: &str, allow: &str, refused: &[&str]) {
    let uri = format!("/act/{path}");
    let (s, h, _) = send(st, "OPTIONS", &uri, "text/plain", b"").await;
    assert_eq!(s, StatusCode::NO_CONTENT, "OPTIONS {path}");
    assert_eq!(h[header::ALLOW], allow, "OPTIONS {path}");
    for method in refused {
        let (s, h, _) = send(st, method, &uri, "text/plain", b"").await;
        assert_eq!(s, StatusCode::METHOD_NOT_ALLOWED, "{method} {path}");
        assert_eq!(h.get(header::ALLOW).and_then(|v| v.to_str().ok()), Some(allow), "{method} {path}");
    }
}

#[tokio::test]
async fn a_bare_object_path_with_no_accessor_names_head() {
    let st = state_with_accessors(&[]);
    assert_object_allow(&st, "acc/1", "GET, HEAD, PUT, DELETE, OPTIONS", &["POST", "PATCH"]).await;
}

#[tokio::test]
async fn a_create_accessor_adds_post_after_head() {
    let st = state_with_accessors(&[("create", VerbKind::Action)]);
    assert_object_allow(&st, "acc/1", "GET, HEAD, POST, PUT, DELETE, OPTIONS", &["PATCH"]).await;
}

#[tokio::test]
async fn a_set_or_update_accessor_adds_patch_and_head_stays() {
    for name in ["set", "update"] {
        let st = state_with_accessors(&[(name, VerbKind::Action)]);
        assert_object_allow(&st, "acc/1", "GET, HEAD, PUT, PATCH, DELETE, OPTIONS", &["POST"]).await;
    }
}

/// Guard: a mount path ignores the accessors and still names `HEAD`.
#[tokio::test]
async fn a_secrets_mount_path_names_head_and_no_accessor_method() {
    let st = state_with_accessors(&[("create", VerbKind::Action), ("set", VerbKind::Action)]);
    assert_object_allow(&st, "sec/1", "GET, HEAD, PUT, DELETE, OPTIONS", &["POST", "PATCH"]).await;
}

const RUNNER_REL: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";

/// What a client reads off the socket: the status, every header line, and the bytes after the head.
struct Wire {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Wire {
    fn all(&self, name: &str) -> Vec<&str> {
        self.headers.iter().filter(|(n, _)| n == name).map(|(_, v)| v.as_str()).collect()
    }
}

/// One request on its own connection, so no header the server adds or strips goes unseen.
async fn wire(addr: std::net::SocketAddr, method: &str, path: &str, extra: &str) -> Wire {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut s = tokio::net::TcpStream::connect(addr).await.expect("connect");
    let req = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{extra}\r\n");
    s.write_all(req.as_bytes()).await.expect("send");
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).await.expect("read");
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").expect("a complete head");
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut lines = head.split("\r\n");
    let status = lines.next().and_then(|l| l.split(' ').nth(1)).and_then(|c| c.parse().ok()).expect("status line");
    let headers =
        lines.filter_map(|l| l.split_once(':')).map(|(n, v)| (n.to_ascii_lowercase(), v.trim().to_string())).collect();
    let out = Wire { status, headers, body: raw[split + 4..].to_vec() };
    eprintln!("wire {method} {path} {extra:?} -> {} content-length={:?}", out.status, out.all("content-length"));
    out
}

/// A served host with JavaScript HTTP functions `n204:v` and `n200:v` and a stored object `things/1`. `None` without
/// the runner.
async fn serve_wire() -> Option<std::net::SocketAddr> {
    let js = built(RUNNER_REL, Artifact::Js)?;
    let exec = WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor");
    let st = mk_state(Arc::new(exec), None, Default::default());
    crate::bootstrap::bootstrap_js_runner(&st, &js);
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.http_verbs = Some(HttpVerbsConfig::for_test(&[], &[], false));
    let st = Arc::new(st);
    crate::discovery::refresh_advertised_features(&st);
    for (route, src) in [
        ("n204:v", "function handle(i){ return {status: 204}; }"),
        ("n200:v", "function handle(i){ return {status: 200, body: 'hello'}; }"),
    ] {
        let q = format!("verb={route}&kind=function&lang=text/javascript&http=true&exec=public");
        deploy(&st, &q, "text/javascript", src.as_bytes()).await;
    }
    let (s, _, b) = send(&st, "PUT", "/act/things/1", "application/json", br#"{"v":"1"}"#).await;
    assert_eq!(s, StatusCode::CREATED, "{}", String::from_utf8_lossy(&b));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let router = crate::build_router(st, Vec::new());
    tokio::spawn(async move { axum::serve(listener, router).await.expect("serve") });
    Some(addr)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_204_carries_no_content_length_on_the_wire_for_get_or_head() {
    let Some(addr) = serve_wire().await else { return };
    let get = wire(addr, "GET", "/act/n204:v", "").await;
    assert_eq!(get.status, 204);
    assert_eq!(get.all("content-length"), Vec::<&str>::new(), "GET");
    let head = wire(addr, "HEAD", "/act/n204:v", "").await;
    assert_eq!(head.status, 204);
    assert!(head.body.is_empty());
    assert_eq!(head.all("content-length"), Vec::<&str>::new(), "HEAD");
}

/// A `304` may name only the length the `200` would have had, so `0` is wrong for a representation that has bytes.
#[tokio::test(flavor = "multi_thread")]
async fn a_304_names_no_length_but_the_200s_on_the_wire() {
    let Some(addr) = serve_wire().await else { return };
    for path in ["/act/things/1", "/act/n200:v"] {
        let ok = wire(addr, "GET", path, "").await;
        assert_eq!(ok.status, 200, "{path}");
        let tag = ok.all("etag").first().map(|t| t.to_string());
        let Some(tag) = tag else { panic!("{path} sent no ETag, so no 304 can be asked for") };
        let len = ok.body.len().to_string();
        for method in ["GET", "HEAD"] {
            let r = wire(addr, method, path, &format!("If-None-Match: {tag}\r\n")).await;
            assert_eq!(r.status, 304, "{method} {path}");
            assert!(r.body.is_empty(), "{method} {path}");
            let sent = r.all("content-length");
            assert!(
                sent.is_empty() || sent == [len.as_str()],
                "{method} {path}: content-length {sent:?}, 200 has {len}"
            );
        }
    }
}

/// Guard: `HEAD` of a `200` or a `404` problem names the `GET`'s exact length once.
#[tokio::test(flavor = "multi_thread")]
async fn head_names_the_gets_length_on_the_wire() {
    let Some(addr) = serve_wire().await else { return };
    for (path, status) in [("/act/things/1", 200), ("/act/n200:v", 200), ("/act/things/absent", 404)] {
        let get = wire(addr, "GET", path, "").await;
        assert_eq!(get.status, status, "{path}");
        assert!(!get.body.is_empty(), "{path}: an empty body compares nothing");
        let head = wire(addr, "HEAD", path, "").await;
        assert_eq!(head.status, status, "{path}");
        assert!(head.body.is_empty(), "{path}");
        assert_eq!(head.all("content-length"), [get.body.len().to_string()], "{path}");
    }
}

/// A handler that states a length itself, as an embedder's route may: a `204` loses it, a `304` keeps it.
#[tokio::test]
async fn a_length_a_handler_states_stays_on_a_304_only() {
    use axum::routing::get;
    let stated = |s: StatusCode| async move { (s, [(header::CONTENT_LENGTH, "5")]) };
    let app = axum::Router::new()
        .route("/204", get(move || stated(StatusCode::NO_CONTENT)))
        .route("/304", get(move || stated(StatusCode::NOT_MODIFIED)))
        .layer(axum::middleware::from_fn(crate::server::middleware::bodyless_length_middleware));
    for (path, want) in [("/204", None), ("/304", Some("5"))] {
        for method in ["GET", "HEAD"] {
            let req = Request::builder().method(method).uri(path).body(Body::empty()).expect("request");
            let r = app.clone().oneshot(req).await.expect("response");
            let got = r.headers().get(header::CONTENT_LENGTH).map(|v| v.to_str().expect("ascii"));
            assert_eq!(got, want, "{method} {path}");
        }
    }
}
