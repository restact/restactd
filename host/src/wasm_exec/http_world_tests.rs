//! HTTP-shaped verbs, the host side of the WIT change (ADR-0161 D2, D6, D24): the linker defines the
//! `request` and `response` interfaces, a component importing either is refused at upload while the
//! host does not advertise `verb-http-handler`, and `wit/http.wit` declares exactly the four
//! approved worlds.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::store::{MemStore, Store};
use crate::tests::link_at_deploy_tests::{opts, verb_component};
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use std::path::PathBuf;
use tower::ServiceExt;

/// A component importing one function of a host interface with the exact signature `wit/http.wit`
/// gives it. The linker checks the signature, so an undefined interface and a mistyped one both fail.
fn importing(interface: &str, func: &str, sig: &str) -> Vec<u8> {
    wat::parse_str(format!(r#"(component (import "rest-act:plugin/{interface}@0.1.0" (instance (type $e (record (field "code" string) (field "message" string))) (export "invocation-error" (type $e2 (eq $e))) (export "{func}" (func {sig})))))"#))
        .expect("fixture is valid WAT")
}

fn http_surface() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("request.method", importing("request", "method", "(result string)")),
        (
            "request.header",
            importing("request", "header", r#"(param "name" string) (result (result (option string) (error $e2)))"#),
        ),
        (
            "request.query",
            importing("request", "query", r#"(param "name" string) (result (result (option string) (error $e2)))"#),
        ),
        (
            "request.query-all",
            importing("request", "query-all", r#"(param "name" string) (result (result (list string) (error $e2)))"#),
        ),
        (
            "response.set-status",
            importing("response", "set-status", r#"(param "status" u16) (result (result (error $e2)))"#),
        ),
        (
            "response.set-header",
            importing(
                "response",
                "set-header",
                r#"(param "name" string) (param "value" string) (result (result (error $e2)))"#,
            ),
        ),
        (
            "response.set-content-type",
            importing("response", "set-content-type", r#"(param "value" string) (result (result (error $e2)))"#),
        ),
    ]
}

#[test]
fn the_linker_defines_every_request_and_response_function() {
    let exec = WasmtimeExecutor::new(Arc::new(MemStore::new()) as Arc<dyn Store>).expect("executor");
    for (what, bytes) in http_surface() {
        let (component, _) =
            crate::compile_cache::load_component(None, &exec.ctx.engine, &bytes).expect("fixture compiles");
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
    let st = crate::tests::http_tests::fresh_state();
    for iface in ["response", "request"] {
        let bytes = verb_component(&format!(r#"(import "rest-act:plugin/{iface}@0.1.0" (instance))"#));
        let r = Request::builder()
            .method("POST")
            .uri(format!("/act/modules?verb=http/{iface}:probe&kind=action"))
            .header(header::CONTENT_TYPE, "application/wasm")
            .body(Body::from(bytes))
            .unwrap();
        let resp = crate::grants::test_router(&st).oneshot(r).await.expect("response");
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{iface}");
        let text =
            String::from_utf8_lossy(&axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap()).to_string();
        assert!(text.contains("disallowed-import"), "{iface}: {text}");
        assert!(text.contains(&format!("rest-act:plugin/{iface}")), "{iface}: names the import: {text}");
    }
}

// ---- the stub `request`/`response` behaviour, driven through a real guest and the linker ----

/// A component that imports `response.set-status`, calls it with a status the stub refuses, drops
/// the returned error, then runs `after`. It is linked through `ctx.linker`, which skips the deploy
/// gate (the upload refusal is tested above).
fn calls_set_status_then(after: &str) -> Vec<u8> {
    wat::parse_str(format!(
        r#"(component
  (import "rest-act:plugin/response@0.1.0" (instance $resp
    (type $e (record (field "code" string) (field "message" string)))
    (export "invocation-error" (type $e2 (eq $e)))
    (export "set-status" (func (param "status" u16) (result (result (error $e2)))))))
  (core module $mem
    (memory (export "memory") 1)
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 512))
  (core instance $mi (instantiate $mem))
  (alias export $resp "set-status" (func $set))
  (core func $lowered (canon lower (func $set) (memory (core memory $mi "memory")) (realloc (core func $mi "realloc"))))
  (core instance $r (export "set-status" (func $lowered)))
  (core module $m
    (import "m" "memory" (memory 1))
    (import "r" "set-status" (func $ss (param i32 i32)))
    (func (export "invoke") (param i32 i32) (result i32)
      i32.const 201
      i32.const 256
      call $ss
      {after}
      i32.const 0))
  (core instance $i (instantiate $m (with "m" (instance $mi)) (with "r" (instance $r))))
  (type $err0 (record (field "code" string) (field "message" string)))
  (export $err "invocation-error" (type $err0))
  (type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
  (func (export "invoke") (type $f)
    (canon lift (core func $i "invoke") (memory (core memory $mi "memory")) (realloc (core func $mi "realloc")))))"#
    ))
    .expect("fixture is valid WAT")
}

fn run(bytes: &[u8], fuel: u64) -> std::result::Result<Vec<u8>, InvokeError> {
    let (_store, exec) = super::store_read_fault_tests::setup_on(Arc::new(MemStore::new()));
    let (component, _) = crate::compile_cache::load_component(None, &exec.ctx.engine, bytes).expect("fixture compiles");
    let ip = exec.ctx.linker.instantiate_pre(&component).expect("the linker defines response");
    let pre: VerbPre = Arc::new(PluginObjectComposeEventLlmHttpHandlerPre::new(ip).expect("world"));
    let state = super::store_read_fault_tests::frame(&exec, "alice");
    instantiate_and_call(&exec.ctx.engine, &pre, state, 100, exec.ctx.tick_ms, fuel, Vec::new()).0
}

#[test]
fn a_refused_setter_is_sticky_even_when_the_verb_swallows_it() {
    let (status, code, detail) =
        crate::http_util::invoke_error_parts(run(&calls_set_status_then(""), 1_000_000).expect_err("sticky refusal"));
    assert_eq!((status.as_u16(), code.as_str()), (500, "invalid-verb-response"), "{detail}");
    assert!(detail.contains("response.set-status") && detail.contains("http=true"), "{detail}");
}

/// The sticky refusal also replaces a guest's own error return (tag 1 at the result area).
#[test]
fn a_refused_setter_wins_over_the_guests_own_error() {
    let bytes = calls_set_status_then("i32.const 0 i32.const 1 i32.store");
    let (status, code, detail) =
        crate::http_util::invoke_error_parts(run(&bytes, 1_000_000).expect_err("sticky refusal"));
    assert_eq!((status.as_u16(), code.as_str()), (500, "invalid-verb-response"), "{detail}");
}

#[test]
fn a_trap_or_a_limit_wins_over_the_sticky_refusal() {
    let (_, code, detail) =
        crate::http_util::invoke_error_parts(run(&calls_set_status_then("unreachable"), 1_000_000).expect_err("trap"));
    assert_ne!(code, "invalid-verb-response", "a trap outcome wins: {detail}");
    let (_, code, detail) = crate::http_util::invoke_error_parts(
        run(&calls_set_status_then("(loop $l br $l)"), 100_000).expect_err("fuel"),
    );
    assert_eq!(code, "cpu-budget", "a limit outcome wins: {detail}");
}

#[test]
fn request_method_is_the_kinds_and_header_refuses_every_name_boundedly() {
    use super::rest_act::plugin::request::Host as _;
    let (_store, exec) = super::store_read_fault_tests::setup_on(Arc::new(MemStore::new()));
    let mut st = super::store_read_fault_tests::frame(&exec, "alice");
    assert_eq!(st.method().expect("method"), "POST");
    st.kind = VerbKind::Function;
    assert_eq!(st.method().expect("method"), "GET");
    let e = st.header("x-api-key".into()).expect("no trap").expect_err("every name is refused");
    assert_eq!(e.code, "invalid-input");
    assert!(e.message.contains("x-api-key") && e.message.contains("request_headers"), "{}", e.message);
    // 64 is not a multiple of 3, so the cut must back off to a char boundary.
    let long = "€".repeat(3 * 1024);
    let e = st.header(long).expect("no trap").expect_err("refused");
    assert!(e.message.len() < 400, "the echoed name is bounded: {} bytes", e.message.len());
    assert!(
        e.message.contains(&"€".repeat(21)) && !e.message.contains(&"€".repeat(22)),
        "cut at 63 bytes: {}",
        e.message
    );
}

fn wit_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("wit")
}

// ---- `host.api-root` (ADR-0204) ----

/// A component whose `invoke` returns what `host.api-root` answered.
const RETURNS_API_ROOT: &str = r#"(component
  (import "rest-act:plugin/host@0.1.0" (instance $h (export "api-root" (func (result string)))))
  (core module $mem
    (memory (export "memory") 1)
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 512))
  (core instance $mi (instantiate $mem))
  (alias export $h "api-root" (func $root))
  (core func $lowered (canon lower (func $root) (memory (core memory $mi "memory")) (realloc (core func $mi "realloc"))))
  (core instance $hi (export "api-root" (func $lowered)))
  (core module $m
    (import "m" "memory" (memory 1))
    (import "h" "api-root" (func $root (param i32)))
    (func (export "invoke") (param i32 i32) (result i32)
      i32.const 260
      call $root
      i32.const 256))
  (core instance $i (instantiate $m (with "m" (instance $mi)) (with "h" (instance $hi))))
  (type $err0 (record (field "code" string) (field "message" string)))
  (export $err "invocation-error" (type $err0))
  (type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
  (func (export "invoke") (type $f)
    (canon lift (core func $i "invoke") (memory (core memory $mi "memory")) (realloc (core func $mi "realloc")))))"#;

/// The function belongs to every verb: this executor advertises no `verb-http-handler` and the verb is not an HTTP one.
#[test]
fn a_component_importing_host_api_root_links_and_reads_act_with_the_http_switch_off() {
    let exec = WasmtimeExecutor::new(Arc::new(MemStore::new()) as Arc<dyn Store>).expect("executor");
    let bytes = wat::parse_str(RETURNS_API_ROOT).expect("fixture is valid WAT");
    exec.deploy("http:apiRootProbe", &bytes, opts(VerbKind::Function, false, false)).expect("the component links");
    let anonymous = Principal::anonymous();
    let out = exec.invoke("http:apiRootProbe", Some(VerbKind::Function), &anonymous, Vec::new()).expect("runs");
    assert_eq!(String::from_utf8_lossy(&out), "/act");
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
    let interfaces: Vec<&str> = text
        .lines()
        .filter_map(|l| l.strip_prefix("interface "))
        .map(|r| r.trim_end_matches(|c: char| c == '{' || c.is_whitespace()))
        .collect();
    assert_eq!(interfaces, ["request", "response"], "wit/http.wit declares the request and response interfaces");

    let baseline = std::fs::read_to_string(wit_dir().join(".contract-baseline")).unwrap();
    assert!(baseline.lines().any(|l| l.ends_with("  http.wit")), "wit/.contract-baseline blesses http.wit");
    let packaged = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("wit").join("http.wit");
    assert_eq!(
        std::fs::read(&packaged).expect("host/wit/http.wit exists"),
        text.as_bytes(),
        "host/wit is a copy of wit/"
    );
}

/// A script verb that never deployed with `http=true` holds neither global: its call ends the invocation as
/// `500 trap`, even if the script catches the error. Needs the built JavaScript runner's globals.
fn non_http_script_call_traps(route: &str, src: &str, want_in_message: &str) {
    let js = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    let Ok(runner) = std::fs::read(js) else {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Js, "js-runner.wasm");
        return;
    };
    let exec = WasmtimeExecutor::new(Arc::new(MemStore::new()) as Arc<dyn Store>).expect("executor");
    exec.register_script_runtime("text/javascript", &runner).expect("register js runner");
    let mut o = opts(VerbKind::Action, false, false);
    o.source_media_type = "text/javascript".to_string();
    o.limits = Limits { wall_clock_ms: 30_000, ..Limits::default() };
    exec.deploy_source(route, src.as_bytes(), o).expect("deploy");
    let alice = Principal { subject: Some("alice".into()), ..Default::default() };
    let err = exec.invoke(route, Some(VerbKind::Action), &alice, Vec::new()).expect_err("the call ends the invocation");
    let super::InvokeError::VerbFailed(failure) = &err else { panic!("not a failed verb: {err:?}") };
    let member = failure.member().expect("the runtime's message is kept").to_string();
    assert!(member.contains(want_in_message), "{member}");
    let (status, code, detail) = crate::http_util::invoke_error_parts(err);
    assert_eq!(status.as_u16(), 500, "{code}: {detail}");
    assert_eq!((code.as_str(), detail.as_str()), ("trap", crate::failure::TRAP_DETAIL));
}

#[test]
fn a_non_http_script_verb_calling_a_setter_traps() {
    let src = r#"function invoke(i){ try { response.setStatus(201); } catch (e) {} return "ok"; }"#;
    non_http_script_call_traps("http:trapProbe", src, "setStatus");
}

/// `request.query` and `request.queryAll` sit behind the same guard as `header` (ADR-0161 D6).
#[test]
fn a_non_http_script_verb_reading_a_query_parameter_traps() {
    for call in ["query", "queryAll"] {
        let src = format!(r#"function invoke(i){{ try {{ request.{call}("x"); }} catch (e) {{}} return "ok"; }}"#);
        non_http_script_call_traps(&format!("http:queryTrap{call}"), &src, call);
    }
}
