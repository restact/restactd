//! Every 413 the host answers for request content over a size cap is an `application/problem+json` document with `restact_code` `payload-too-large`.
//!
//! Three refusals qualify. The module cap (10 MiB) answers `payload-too-large`, not
//! `module-too-large`; the request-body ceiling that axum applies on the `/act` routes (12 MiB) and the custom-route body
//! read answer it too, never a bare text 413. `object-too-large` stays the code for object
//! data over its own cap; this is the code for the request.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::store::MemStore;
use crate::wasm_exec::WasmtimeExecutor;

const MIB: usize = 1024 * 1024;
/// The module cap and the request-body ceiling, as the operator-facing docs state them.
const MODULE_CAP: usize = 10 * MIB;
const BODY_CAP: usize = 12 * MIB;

struct Wire {
    status: StatusCode,
    ctype: String,
    text: String,
    json: Value,
}

impl Wire {
    /// The refusal is a problem document: the right content type, a body that parses, the status
    /// repeated inside it, and the code.
    fn assert_payload_too_large(&self, what: &str) {
        assert_eq!(self.status, StatusCode::PAYLOAD_TOO_LARGE, "{what}: {}", self.text);
        assert!(
            self.ctype.starts_with("application/problem+json"),
            "{what}: content type {:?}, body {}",
            self.ctype,
            self.text
        );
        assert_eq!(self.json["restact_code"], "payload-too-large", "{what}: {}", self.text);
        assert_eq!(self.json["status"], 413, "{what}: {}", self.text);
    }
}

fn state() -> Arc<AppState> {
    let exec = WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor");
    crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default())
}

async fn send(router: axum::Router, req: Request<Body>) -> Wire {
    let resp = router.oneshot(req).await.expect("response");
    let status = resp.status();
    let ctype = resp.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    Wire { status, ctype, text, json }
}

fn upload(len: usize) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/act/modules?verb=big:mod&kind=action")
        .header(header::CONTENT_TYPE, "application/wasm")
        .body(Body::from(vec![0u8; len]))
        .expect("request")
}

/// A module one byte over the module cap. The host's own check answers it, so the code is
/// `payload-too-large`; `module-too-large` is not a code.
#[tokio::test]
async fn a_module_over_the_module_cap_is_payload_too_large() {
    let w = send(crate::build_router(state(), Vec::new()), upload(MODULE_CAP + 1)).await;
    w.assert_payload_too_large("module over the module cap");
    assert!(!w.text.contains("module-too-large"), "{}", w.text);
}

/// Control: a body exactly at the module cap is not refused for size. It is not a component, so
/// the deploy says so, which proves the 413 above is the cap and not a blanket refusal of big bodies.
#[tokio::test]
async fn a_module_at_the_module_cap_is_not_refused_for_size() {
    let w = send(crate::build_router(state(), Vec::new()), upload(MODULE_CAP)).await;
    assert_ne!(w.status, StatusCode::PAYLOAD_TOO_LARGE, "{}", w.text);
}

/// A body past the request-body ceiling is cut by axum's `DefaultBodyLimit` before the handler
/// runs. The answer carries the code, never a bare text 413; the upload route is one of the
/// places it lands.
#[tokio::test]
async fn an_upload_over_the_request_body_ceiling_is_payload_too_large() {
    let w = send(crate::build_router(state(), Vec::new()), upload(BODY_CAP + 1)).await;
    w.assert_payload_too_large("upload over the request-body ceiling");
}

/// The same ceiling on the data plane: a PUT whose body is over it.
#[tokio::test]
async fn a_data_plane_put_over_the_request_body_ceiling_is_payload_too_large() {
    let req = Request::builder()
        .method("PUT")
        .uri("/act/big/object")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(vec![b' '; BODY_CAP + 1]))
        .expect("request");
    let w = send(crate::build_router(state(), Vec::new()), req).await;
    w.assert_payload_too_large("data-plane PUT over the request-body ceiling");
}

fn embedder_app(st: Arc<AppState>) -> axum::Router {
    let mut builder = crate::HostBuilder::new().register_route(
        "POST",
        "/probe/sink",
        Arc::new(|rc: crate::RouteContext| Ok(crate::RouteResponse::status(200, format!("read {}", rc.body.len())))),
    );
    let routes = builder.take_routes();
    crate::build_router(st, routes)
}

fn sink(len: usize) -> Request<Body> {
    Request::builder().method("POST").uri("/probe/sink").body(Body::from(vec![b'x'; len])).expect("request")
}

/// An embedder's route reads its body through the host, which bounds it. Past the bound the
/// handler never runs and the caller gets the problem document, not a bare text 413.
#[tokio::test]
async fn an_embedder_route_body_over_the_cap_is_payload_too_large() {
    let w = send(embedder_app(state()), sink(BODY_CAP + 1)).await;
    w.assert_payload_too_large("embedder route body over the cap");
    assert!(!w.text.contains("read "), "the handler must not run on a refused body: {}", w.text);
}

/// Control for the above: a body under the cap reaches the handler in full.
#[tokio::test]
async fn an_embedder_route_body_under_the_cap_reaches_the_handler() {
    let w = send(embedder_app(state()), sink(MIB)).await;
    assert_eq!(w.status, StatusCode::OK, "{}", w.text);
    assert_eq!(w.text, format!("read {MIB}"));
}

/// An embedder route that answers 413 itself keeps its body and content type: the host's rewrite
/// of axum's text 413 covers only the routes the host mounts.
#[tokio::test]
async fn an_embedder_routes_own_413_is_left_alone() {
    let mut builder = crate::HostBuilder::new().register_route(
        "POST",
        "/probe/own413",
        Arc::new(|_rc: crate::RouteContext| Ok(crate::RouteResponse::status(413, "mine"))),
    );
    let w = send(
        crate::build_router(state(), builder.take_routes()),
        Request::builder().method("POST").uri("/probe/own413").body(Body::empty()).expect("request"),
    )
    .await;
    assert_eq!(w.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(w.text, "mine");
    assert!(!w.ctype.starts_with("application/problem+json"), "{:?}", w.ctype);
}
