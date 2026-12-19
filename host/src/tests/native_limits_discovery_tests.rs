//! A native verb's descriptor advertises the wall-clock limit and no memory or compute limit: the host does not
//! enforce those two for a server-provided verb. An uploaded verb's descriptor and the document's
//! `defaultCapabilities` keep all three. Checked on every surface that carries a descriptor: the discovery
//! document, `:verb/meta` and `/openapi.json`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

use crate::policy::Policy;
use crate::store::MemStore;
use crate::wasm_exec::{DeployOptions, Limits, NativeVerbSpec, VerbKind, WasmtimeExecutor};

const EXEMPT: [&str; 2] = ["maxComputeUnits", "maxMemoryBytes"];

fn state() -> Arc<crate::app_state::AppState> {
    let exec = WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor");
    let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("anonymous"));
    spec.limits = Limits { wall_clock_ms: 1500, ..Limits::default() };
    exec.register_native_verb("nlim:native", spec, Arc::new(|_| Ok(b"{}".to_vec())));
    let opts = DeployOptions {
        policy: Policy::default_for("anonymous"),
        limits: Limits { wall_clock_ms: 1500, ..Limits::default() },
        ..crate::tests::wasi_wall_tests::wait_opts()
    };
    let comp = crate::tests::link_at_deploy_tests::verb_component("");
    exec.deploy("nlim:upload", &comp, opts).expect("deploy the uploaded control");
    crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default())
}

async fn get_json(st: &Arc<crate::app_state::AppState>, uri: &str) -> Value {
    let req = Request::builder().method("GET").uri(uri).header(header::HOST, "localhost").body(Body::empty()).unwrap();
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    assert_eq!(status, StatusCode::OK, "GET {uri}: {}", String::from_utf8_lossy(&bytes));
    serde_json::from_slice(&bytes).unwrap()
}

/// The native has the wall and neither exempt member; the uploaded control has all three, so the cell cannot pass
/// because the fixture lost its limits.
fn check(what: &str, native: &Value, upload: &Value) {
    assert_eq!(native["maxDurationSeconds"], 1.5, "{what}: a native verb advertises its wall: {native}");
    for k in EXEMPT {
        assert!(
            native.get(k).is_none(),
            "{what}: a native verb is exempt from the limit and must not advertise {k}: {native}"
        );
        assert!(upload.get(k).is_some(), "{what}: an uploaded verb keeps {k}: {upload}");
    }
    assert_eq!(upload["maxDurationSeconds"], 1.5, "{what}: the uploaded control: {upload}");
}

#[tokio::test]
async fn the_discovery_document_omits_exempt_limits_for_a_native_only() {
    let st = state();
    let doc = get_json(&st, "/.well-known/restact").await;
    let cap = |route: &str| {
        let e = doc["verbs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["route"] == route)
            .unwrap_or_else(|| panic!("{route} is not listed"));
        e["verb"]["capabilities"].clone()
    };
    check("discovery", &cap("nlim:native"), &cap("nlim:upload"));
    let d = &doc["service"]["defaultCapabilities"];
    for k in EXEMPT.into_iter().chain(["maxDurationSeconds"]) {
        assert!(d.get(k).is_some(), "defaultCapabilities describes deployed verbs and keeps {k}: {d}");
    }
}

#[tokio::test]
async fn the_meta_descriptor_omits_exempt_limits_for_a_native_only() {
    let st = state();
    let cap = |v: Value| v["verb"]["capabilities"].clone();
    let native = get_json(&st, "/act/nlim:native/meta").await;
    let upload = get_json(&st, "/act/nlim:upload/meta").await;
    check("meta", &cap(native), &cap(upload));
}

#[tokio::test]
async fn the_openapi_document_omits_exempt_limits_for_a_native_only() {
    let st = state();
    let doc = get_json(&st, "/openapi.json").await;
    let cap = |route: &str| {
        let (_, item) = doc["paths"]
            .as_object()
            .unwrap()
            .iter()
            .find(|(p, _)| p.ends_with(route))
            .unwrap_or_else(|| panic!("{route} is not in /openapi.json"));
        let op = item
            .as_object()
            .unwrap()
            .values()
            .find(|o| o.get("x-restact-verb").is_some())
            .unwrap_or_else(|| panic!("{route}: no x-restact-verb"));
        op["x-restact-verb"]["capabilities"].clone()
    };
    check("openapi", &cap("nlim:native"), &cap("nlim:upload"));
}
