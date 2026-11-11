//! HTTP-shaped verbs, the host side of the WIT change (ADR-0161 D2, D6, D24): the linker defines the
//! `request` and `response` interfaces, a component importing either is refused at upload while the
//! host does not advertise `verb-http-handler`, and `wit/http.wit` declares exactly the four
//! approved worlds.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::link_at_deploy_tests::{opts, verb_component};
use crate::store::{MemStore, Store};
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use std::path::PathBuf;
use tower::ServiceExt;

const INVOCATION_ERROR: &str = r#"(record (field "code" string) (field "message" string))"#;

/// A component importing one function of a host interface with the exact signature `wit/http.wit`
/// gives it. The linker checks the signature, so an undefined interface and a mistyped one both fail.
fn importing(interface: &str, func: &str, sig: &str) -> Vec<u8> {
    wat::parse_str(format!(r#"(component (import "rest-act:plugin/{interface}@0.1.0" (instance (export "{func}" (func {sig})))))"#))
        .expect("fixture is valid WAT")
}

fn http_surface() -> Vec<(&'static str, Vec<u8>)> {
    let err = INVOCATION_ERROR;
    vec![
        ("request.method", importing("request", "method", "(result string)")),
        (
            "request.header",
            importing("request", "header", &format!(r#"(param "name" string) (result (result (option string) (error {err})))"#)),
        ),
        ("response.set-status", importing("response", "set-status", &format!(r#"(param "status" u16) (result (result (error {err})))"#))),
        (
            "response.set-header",
            importing("response", "set-header", &format!(r#"(param "name" string) (param "value" string) (result (result (error {err})))"#)),
        ),
        (
            "response.set-content-type",
            importing("response", "set-content-type", &format!(r#"(param "value" string) (result (result (error {err})))"#)),
        ),
    ]
}

#[test]
fn the_linker_defines_every_request_and_response_function() {
    let exec = WasmtimeExecutor::new(Arc::new(MemStore::new()) as Arc<dyn Store>).expect("executor");
    for (what, bytes) in http_surface() {
        let component = wasmtime::component::Component::new(&exec.ctx.engine, &bytes).expect("fixture compiles");
        if let Err(e) = exec.ctx.linker.instantiate_pre(&component) {
            panic!("the linker must define {what} with the signature wit/http.wit gives it: {e:#}");
        }
    }
}

#[test]
fn host_interfaces_list_request_and_response() {
    for name in ["request", "response"] {
        assert!(HOST_INTERFACES.contains(&name), "HOST_INTERFACES must list `{name}`: {HOST_INTERFACES:?}");
    }
}

/// The upload refusal must come from the token gate, not from the host not knowing the interface:
/// the interfaces are defined (asserted first), so the refusal is the host-state half of D2/D6.
#[test]
fn a_component_importing_response_or_request_is_refused_at_upload_without_the_token() {
    host_interfaces_list_request_and_response();
    let exec = WasmtimeExecutor::new(Arc::new(MemStore::new()) as Arc<dyn Store>).expect("executor");
    for iface in ["response", "request"] {
        let bytes = verb_component(&format!(r#"(import "rest-act:plugin/{iface}@0.1.0" (instance))"#));
        match exec.deploy(&format!("http:{iface}Probe"), &bytes, opts(VerbKind::Action, false, false)) {
            Err(DeployError::DisallowedImport(m)) => {
                assert!(m.contains(&format!("rest-act:plugin/{iface}")), "{iface}: the refusal names the import: {m}");
            }
            Err(other) => panic!("{iface}: expected DisallowedImport, got {other:?}"),
            Ok(_) => panic!("{iface}: a host without verb-http-handler must refuse the import"),
        }
    }
    // The gate is scoped to the two imports: a component with neither still deploys.
    exec.deploy("http:plainProbe", &verb_component(""), opts(VerbKind::Action, false, false))
        .expect("a component without the imports is unaffected");
}

#[tokio::test]
async fn http_upload_of_a_component_importing_response_is_403_disallowed_import() {
    host_interfaces_list_request_and_response();
    let st = crate::http_tests::fresh_state();
    for iface in ["response", "request"] {
        let bytes = verb_component(&format!(r#"(import "rest-act:plugin/{iface}@0.1.0" (instance))"#));
        let r = Request::builder()
            .method("POST")
            .uri(format!("/v1/modules?verb=http/{iface}:probe&kind=action"))
            .header(header::CONTENT_TYPE, "application/wasm")
            .body(Body::from(bytes))
            .unwrap();
        let resp = crate::grants::test_router(&st).oneshot(r).await.expect("response");
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{iface}");
        let text = String::from_utf8_lossy(&axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap()).to_string();
        assert!(text.contains("disallowed-import"), "{iface}: {text}");
        assert!(text.contains(&format!("rest-act:plugin/{iface}")), "{iface}: names the import: {text}");
    }
}

fn wit_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("wit")
}

/// D24: four worlds and no others, in `wit/http.wit`, and the contract baseline blesses the file.
#[test]
fn wit_http_declares_exactly_the_four_approved_worlds() {
    let text = std::fs::read_to_string(wit_dir().join("http.wit")).expect("wit/http.wit exists");
    let mut worlds: Vec<String> = text
        .lines()
        .filter_map(|l| l.strip_prefix("world "))
        .map(|r| r.trim_end_matches(|c: char| c == '{' || c.is_whitespace()).to_string())
        .collect();
    worlds.sort();
    let mut want = vec![
        "plugin-http-handler",
        "plugin-object-http-handler",
        "plugin-object-compose-event-http-handler",
        "plugin-object-compose-event-llm-http-handler",
    ];
    want.sort();
    assert_eq!(worlds, want, "wit/http.wit declares exactly the approved worlds");
    let interfaces: Vec<&str> = text.lines().filter_map(|l| l.strip_prefix("interface ")).map(|r| r.trim_end_matches(|c: char| c == '{' || c.is_whitespace())).collect();
    assert_eq!(interfaces, ["request", "response"], "wit/http.wit declares the request and response interfaces");

    let baseline = std::fs::read_to_string(wit_dir().join(".contract-baseline")).unwrap();
    assert!(baseline.lines().any(|l| l.ends_with("  http.wit")), "wit/.contract-baseline blesses http.wit");
    let packaged = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("wit").join("http.wit");
    assert_eq!(std::fs::read(&packaged).expect("host/wit/http.wit exists"), text.as_bytes(), "host/wit is a copy of wit/");
}

/// A script verb that never deployed with `http=true` may not set a response: the setter answers
/// a sticky `500 invalid-verb-response`, even if the script swallows the first error. Needs the
/// runner's `response` global, so it stays ignored until the JavaScript runner exposes it.
#[test]
#[ignore = "needs the JS runner's `response` global"]
fn a_non_http_script_verb_calling_a_setter_gets_a_sticky_500() {
    let js = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    let Ok(runner) = std::fs::read(js) else {
        crate::require_artifact::missing(crate::require_artifact::Artifact::Js, "js-runner.wasm");
        return;
    };
    let exec = WasmtimeExecutor::new(Arc::new(MemStore::new()) as Arc<dyn Store>).expect("executor");
    exec.register_script_runtime("text/javascript", &runner).expect("register js runner");
    let mut o = opts(VerbKind::Action, false, false);
    o.source_media_type = "text/javascript".to_string();
    o.limits = Limits { wall_clock_ms: 30_000, ..Limits::default() };
    let src = r#"function invoke(i){ try { response.setStatus(201); } catch (e) {} return "ok"; }"#;
    exec.deploy_source("http:stickyProbe", src.as_bytes(), o).expect("deploy");
    let alice = Principal { subject: Some("alice".into()), ..Default::default() };
    let err = exec.invoke("http:stickyProbe", Some(VerbKind::Action), &alice, Vec::new()).expect_err("the setter refusal is sticky");
    let (status, code, message) = crate::http_util::invoke_error_parts(err);
    assert_eq!(status.as_u16(), 500, "{code}: {message}");
    assert_eq!(code, "invalid-verb-response", "{message}");
}
