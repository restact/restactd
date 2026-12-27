//! What a failed verb tells a caller who is not shown the runtime's text (ADR-0214): a fixed
//! sentence, the same whatever the verb held. No caller here may replace the code that failed, so
//! none is shown `restact_failure`; `failure_authority_tests` holds those who may.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::json;
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::policy::Policy;
use crate::store::{MemStore, Store};
use crate::telemetry::test_capture::CaptureLayer;
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{backends, token, uniq, Resp, SECRET};
use crate::tests::require_artifact::{missing, Artifact};
use crate::tests::sec_principal_tests::stock;
use crate::wasm_exec::{NativeVerbSpec, VerbKind, WasmtimeExecutor};
use crate::InvocationError;

/// Every marker starts with this; the wasm fixtures spell it with underscores (a function name).
pub(super) const MARK: &str = "leak-7f3a";
pub(super) const WASM_MARK: &str = "leak_7f3a";

#[derive(Clone, Copy, Debug)]
pub(super) enum Failing {
    Js,
    Py,
    Trap,
    /// A trap of another kind, for the second verb of a byte comparison.
    OtherTrap,
}

impl Failing {
    pub(super) fn status_and_code(self) -> (StatusCode, &'static str) {
        match self {
            Failing::Js | Failing::Py => (StatusCode::UNPROCESSABLE_ENTITY, "script-error"),
            Failing::Trap | Failing::OtherTrap => (StatusCode::INTERNAL_SERVER_ERROR, "trap"),
        }
    }

    /// What the second verb of a byte comparison fails with.
    pub(super) fn other(self) -> Failing {
        match self {
            Failing::Trap => Failing::OtherTrap,
            how => how,
        }
    }
}

pub(super) fn manifest(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel)
}

pub(super) fn js_runner() -> Option<String> {
    let p = manifest("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    if !p.exists() {
        missing(Artifact::Js, "js_runner.wasm");
        return None;
    }
    Some(p.to_string_lossy().into_owned())
}

pub(super) fn example(name: &str, file: &str) -> Option<Vec<u8>> {
    match std::fs::read(manifest(&format!("../examples/{name}/target/wasm32-wasip1/release/{file}.wasm"))) {
        Ok(b) => Some(b),
        Err(_) => {
            missing(Artifact::Demo, file);
            None
        }
    }
}

/// A component whose `invoke` runs `body`, which traps. The function is named after `marker`.
pub(super) fn trapping_wasm(marker: &str, body: &str) -> Vec<u8> {
    let wat = crate::tests::link_at_deploy_tests::INVOKE_EXPORT
        .replace(
            r#"(param i32 i32 i32 i32) (result i32) i32.const 0)"#,
            r#"(param i32 i32 i32 i32) (result i32) i32.const 1024)"#,
        )
        .replace(
            r#"(func (export "invoke") (param i32 i32) (result i32) i32.const 0)"#,
            &format!(r#"(func ${marker} (export "invoke") (param i32 i32) (result i32) {body})"#),
        );
    wat::parse_str(format!("(component {wat})")).expect("fixture is valid WAT")
}

/// A state with authentication on. `natives` run before the executor is shared.
pub(super) fn state_with(store: Arc<dyn Store>, natives: impl FnOnce(&WasmtimeExecutor)) -> Arc<AppState> {
    let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    natives(&exec);
    finish_state(Arc::new(exec), store)
}

fn finish_state(exec: Arc<dyn crate::executors::Executor>, store: Arc<dyn Store>) -> Arc<AppState> {
    let st = crate::tests::http_tests::mk_state(exec, Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    let st = Arc::new(st);
    if let Some(js) = js_runner() {
        crate::bootstrap::bootstrap_js_runner(&st, &js);
    }
    if let Some(py) = crate::tests::http_verb_py_tests::py_runner() {
        crate::bootstrap::bootstrap_py_runner(&st, &py);
    } else {
        missing(Artifact::Py, "py_runner.wasm");
    }
    crate::discovery::refresh_advertised_features(&st);
    st
}

pub(super) fn state(store: Arc<dyn Store>) -> Arc<AppState> {
    state_with(store, |_| {})
}

/// The same state over an isolating executor, with its data directory; `None` without the host binary.
pub(super) fn isolated_state() -> Option<(Arc<AppState>, tempfile::TempDir)> {
    let Some(host) = crate::tests::delegation_stamp_tests::host_binary() else {
        assert_ne!(std::env::var("RESTACT_REQUIRE_JS").as_deref(), Ok("1"), "the restactd binary is required");
        return None;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn Store> =
        Arc::new(crate::store::FsStore::open(crate::store::fs_store_root(dir.path())).expect("FsStore"));
    let inner = WasmtimeExecutor::new(store.clone()).expect("executor");
    let mut pe = crate::process_exec::ProcessExecutor::new(inner, Some(dir.path().to_str().expect("utf8").to_string()))
        .expect("process executor");
    pe.set_confinement(None);
    pe.with_test_compile_child();
    pe.set_exe(host);
    Some((finish_state(Arc::new(pe), store), dir))
}

/// The third member keeps the store's directory alive.
pub(super) fn worlds() -> Vec<(String, Arc<AppState>, Box<dyn std::any::Any>)> {
    let mut all: Vec<(String, Arc<AppState>, Box<dyn std::any::Any>)> = Vec::new();
    for b in backends() {
        all.push((b.name.to_string(), state(b.store.clone()), Box::new(b)));
    }
    if let Some((st, dir)) = isolated_state() {
        all.push(("isolated".to_string(), st, Box::new(dir)));
    }
    all
}

pub(super) fn ns() -> String {
    uniq("fd").replace('-', "")
}

pub(super) async fn deploy(st: &Arc<AppState>, who: &str, route: &str, media: &str, extra: &str, body: Vec<u8>) {
    let lang = if media == "application/wasm" { String::new() } else { format!("&lang={media}") };
    let uri = format!("/act/modules?verb={route}&kind=action&exec=public&wall_ms=30000{lang}{extra}");
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {who}"))
        .header(header::CONTENT_TYPE, media)
        .body(Body::from(body))
        .expect("request");
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.expect("response");
    let status = resp.status();
    let text = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    assert_eq!(status, StatusCode::CREATED, "deploy {route}: {}", String::from_utf8_lossy(&text));
}

pub(super) async fn deploy_js(st: &Arc<AppState>, who: &str, route: &str, extra: &str, src: &str) {
    deploy(st, who, route, "text/javascript", extra, src.as_bytes().to_vec()).await;
}

/// Deploy a verb at `route` that fails with `text` in what its runtime says.
pub(super) async fn deploy_failing(st: &Arc<AppState>, who: &str, route: &str, how: Failing, text: &str) {
    match how {
        Failing::Js => {
            deploy_js(st, who, route, "", &format!("function invoke(i){{\n throw new Error(\"{text}\");\n}}")).await
        }
        Failing::Py => {
            let src = format!("def invoke(input):\n    raise ValueError(\"{text}\")\n");
            deploy(st, who, route, "text/x-python", "", src.into_bytes()).await
        }
        Failing::Trap | Failing::OtherTrap => {
            let body = match how {
                Failing::Trap => "unreachable",
                _ => "(i32.div_s (i32.const 1) (i32.const 0))",
            };
            deploy(st, who, route, "application/wasm", "", trapping_wasm(&text.replace('-', "_"), body)).await
        }
    }
}

pub(super) async fn run(st: &Arc<AppState>, who: Option<&str>, route: &str) -> Resp {
    stock(st, "POST", &format!("/act/{route}"), who, &[], Some(json!({}))).await
}

pub(super) async fn run_text(st: &Arc<AppState>, who: &str, route: &str, input: &str) -> Resp {
    let router = crate::build_router(st.clone(), Vec::new());
    let uri = format!("/act/{route}");
    crate::tests::sec_principal_tests::rq(router, "POST", &uri, Some(who), &[], Some("application/json"), input).await
}

/// Nothing of the runtime's text or position is anywhere in the answer, header fields included.
#[track_caller]
pub(super) fn assert_no_runtime_text(what: &str, r: &Resp) {
    let whole = format!("{:?}\n{}", r.headers, r.text);
    for banned in [MARK, WASM_MARK, "restact_failure", "eval_script", "Traceback", "line ", "nreachable", "ivision"] {
        assert!(!whole.contains(banned), "{what}: `{banned}` reached the caller: {whole}");
    }
}

#[track_caller]
pub(super) fn assert_fixed(what: &str, r: &Resp, how: Failing) {
    let (status, code) = how.status_and_code();
    assert_eq!(r.status, status, "{what}: {}", r.text);
    assert_eq!(r.json["restact_code"], code, "{what}: {}", r.text);
    assert_no_runtime_text(what, r);
    assert!(r.json["detail"].as_str().is_some_and(|d| !d.is_empty()), "{what}: a detail is still sent: {}", r.text);
}

/// Two verbs that fail with other text answer the same bytes.
#[track_caller]
pub(super) fn assert_same(what: &str, a: &Resp, b: &Resp) {
    assert_eq!(a.status, b.status, "{what}");
    assert_eq!(a.text, b.text, "{what}: the body depends on what the verb held");
    assert_eq!(format!("{:?}", a.headers), format!("{:?}", b.headers), "{what}: the headers depend on it");
}

async fn direct_call_answers_a_fixed_sentence(how: Failing) {
    for (name, st, _dir) in worlds() {
        let n = ns();
        let (a, c) = (format!("{n}a:run"), format!("{n}b:run"));
        deploy_failing(&st, &token("alice"), &a, how, &format!("{MARK}-a")).await;
        deploy_failing(&st, &token("alice"), &c, how.other(), &format!("{MARK}-other-longer-text")).await;
        for (who, tok) in [("bob", Some(token("bob"))), ("anonymous", None)] {
            let what = format!("{name} {how:?} as {who}");
            let ra = run(&st, tok.as_deref(), &a).await;
            assert_fixed(&what, &ra, how);
            assert_same(&what, &ra, &run(&st, tok.as_deref(), &c).await);
        }
    }
}

#[tokio::test]
async fn a_failing_javascript_verb_answers_a_fixed_sentence() {
    if js_runner().is_some() {
        direct_call_answers_a_fixed_sentence(Failing::Js).await;
    }
}

#[tokio::test]
async fn a_failing_python_verb_answers_a_fixed_sentence() {
    if crate::tests::http_verb_py_tests::py_runner().is_some() {
        direct_call_answers_a_fixed_sentence(Failing::Py).await;
    }
}

#[tokio::test]
async fn a_trapping_wasm_verb_answers_a_fixed_sentence() {
    direct_call_answers_a_fixed_sentence(Failing::Trap).await;
}

#[tokio::test]
async fn an_error_a_composed_caller_passes_on_answers_a_fixed_sentence() {
    if js_runner().is_none() {
        return;
    }
    for how in [Failing::Js, Failing::Py, Failing::Trap] {
        if matches!(how, Failing::Py) && crate::tests::http_verb_py_tests::py_runner().is_none() {
            continue;
        }
        for (name, st, _dir) in worlds() {
            let n = ns();
            let (alice, carol, bob) = (token("alice"), token("carol"), token("bob"));
            let (callee, outer) = (format!("{n}c:run"), format!("{n}r:run"));
            deploy_failing(&st, &carol, &callee, how, &format!("{MARK}-c")).await;
            deploy_js(
                &st,
                &alice,
                &outer,
                &format!("&calls={callee}"),
                &format!("function invoke(i){{ return compose(\"{callee}\"); }}"),
            )
            .await;
            let direct = format!("{n}d:run");
            deploy_failing(&st, &carol, &direct, how.other(), &format!("{MARK}-unrelated")).await;
            let direct = run(&st, Some(&bob), &direct).await;
            // The outer verb's owner may not replace the callee; the callee's owner may, and is not asked here.
            for (who, tok) in [("alice", &alice), ("bob", &bob)] {
                let what = format!("{name} composed {how:?} as {who}");
                let r = run(&st, Some(tok), &outer).await;
                assert_fixed(&what, &r, how);
                assert_same(&what, &r, &direct);
            }
        }
    }
}

/// The output of a verb that catches the callee's error and returns its text.
fn output(r: &Resp) -> &str {
    r.json.as_str().unwrap_or(&r.text)
}

/// `outer` caught the error of `callee`: it holds the fixed sentence a direct call answers, and
/// nothing more, for a caller who owns both and for one who owns neither.
async fn assert_caught_is_fixed(st: &Arc<AppState>, what: &str, outer: &str, callee: &str, input: &str) {
    let (alice, bob) = (token("alice"), token("bob"));
    let direct = run(st, Some(&bob), callee).await;
    let sentence = direct.json["detail"].as_str().unwrap_or_else(|| panic!("{what}: {}", direct.text)).to_string();
    for (who, tok) in [("alice", &alice), ("bob", &bob)] {
        let what = format!("{what} as {who}");
        let r = run_text(st, tok, outer, input).await;
        assert_eq!(r.status, StatusCode::OK, "{what}: {}", r.text);
        assert_no_runtime_text(&what, &r);
        assert!(output(&r).contains(&sentence), "{what}: {} does not hold {sentence:?}", r.text);
    }
}

#[tokio::test]
async fn a_script_that_catches_a_callees_error_reads_only_the_fixed_sentence() {
    if js_runner().is_none() {
        return;
    }
    for how in [Failing::Js, Failing::Trap] {
        for (_name, st, _dir) in worlds() {
            let n = ns();
            let alice = token("alice");
            let callee = format!("{n}c:run");
            deploy_failing(&st, &alice, &callee, how, &format!("{MARK}-c")).await;
            let calls = format!("&calls={callee}");

            let js = format!("{n}j:run");
            let src = format!(
                "function invoke(i){{ try {{ compose(\"{callee}\"); }} catch (e) {{ return String(e.message); }} }}"
            );
            deploy_js(&st, &alice, &js, &calls, &src).await;
            assert_caught_is_fixed(&st, &format!("JS catching {how:?}"), &js, &callee, "{}").await;

            if crate::tests::http_verb_py_tests::py_runner().is_some() {
                let py = format!("{n}p:run");
                let src = format!(
                "def invoke(input):\n    try:\n        compose(\"{callee}\", \"{{}}\")\n    except RuntimeError as e:\n        return str(e)\n"
            );
                deploy(&st, &alice, &py, "text/x-python", &calls, src.into_bytes()).await;
                assert_caught_is_fixed(&st, &format!("Python catching {how:?}"), &py, &callee, "{}").await;
            }
        }
    }
}

#[tokio::test]
async fn a_compiled_verb_that_catches_a_callees_error_reads_only_the_fixed_sentence() {
    let (Some(probe), Some(_)) = (example("obj-remove-probe", "obj_remove_probe"), js_runner()) else { return };
    let st = state(Arc::new(MemStore::new()));
    let n = ns();
    let alice = token("alice");
    let (callee, outer) = (format!("{n}c:run"), format!("{n}w:run"));
    deploy_failing(&st, &alice, &callee, Failing::Js, &format!("{MARK}-c")).await;
    deploy(&st, &alice, &outer, "application/wasm", &format!("&calls={callee}"), probe).await;
    assert_caught_is_fixed(&st, "Rust catching", &outer, &callee, &format!("call {callee} {{}}")).await;
}

#[tokio::test]
async fn a_native_verb_that_catches_a_callees_error_reads_only_the_fixed_sentence() {
    if js_runner().is_none() {
        return;
    }
    let n = ns();
    let (callee, outer) = (format!("{n}c:run"), format!("{n}n:run"));
    let st = state_with(Arc::new(MemStore::new()), |exec| {
        let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("alice"));
        spec.policy.execute = vec![crate::policy::Subject::Public];
        spec.granted_compose = true;
        spec.allowed_calls.insert(callee.clone());
        let target = callee.clone();
        exec.register_native_verb(
            &outer,
            spec,
            Arc::new(move |ctx| match ctx.compose(&target, b"{}".to_vec()) {
                Ok(out) => Ok(out),
                Err(e) => Ok(format!("{}:{}", e.code, e.message).into_bytes()),
            }),
        );
    });
    deploy_failing(&st, &token("alice"), &callee, Failing::Js, &format!("{MARK}-c")).await;
    assert_caught_is_fixed(&st, "native catching", &outer, &callee, "{}").await;
}

/// `script-error` and `trap` are the host's words: a verb that returns one is answered
/// `invalid-input` naming it, and no verb sets the member.
#[track_caller]
fn assert_typed(what: &str, r: &Resp, typed: &str) {
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{what}: {}", r.text);
    assert_eq!(r.json["restact_code"], "invalid-input", "{what}: {}", r.text);
    assert!(r.json["detail"].as_str().is_some_and(|d| d.contains(&format!("'{typed}'"))), "{what}: {}", r.text);
    assert_eq!(r.json.get("restact_failure"), None, "{what}: {}", r.text);
}

#[tokio::test]
async fn a_native_verb_cannot_type_the_host_failure_codes_or_the_member() {
    let n = ns();
    let routes = [format!("{n}se:run"), format!("{n}tr:run"), format!("{n}own:run")];
    let typed = [("script-error", "typed"), ("trap", "typed"), ("widget", r#"{"restact_failure":{"message":"x"}}"#)];
    let st = state_with(Arc::new(MemStore::new()), |exec| {
        for (route, (code, message)) in routes.iter().zip(typed) {
            exec.register_native_verb(
                route,
                NativeVerbSpec::new(VerbKind::Action, Policy::default_for("alice")),
                Arc::new(move |_| Err(InvocationError { code: code.into(), message: message.into() })),
            );
        }
    });
    let alice = token("alice");
    assert_typed("native script-error", &run(&st, Some(&alice), &routes[0]).await, "script-error");
    assert_typed("native trap", &run(&st, Some(&alice), &routes[1]).await, "trap");
    let own = run(&st, Some(&alice), &routes[2]).await;
    assert_eq!(own.json["restact_code"], "widget", "{}", own.text);
    assert_eq!(own.json.get("restact_failure"), None, "{}", own.text);
}

#[tokio::test]
async fn a_compiled_verb_cannot_type_the_host_failure_codes_or_the_member() {
    let Some(probe) = example("obj-remove-probe", "obj_remove_probe") else { return };
    let st = state(Arc::new(MemStore::new()));
    let alice = token("alice");
    let route = format!("{}w:run", ns());
    deploy(&st, &alice, &route, "application/wasm", "", probe).await;
    for typed in ["script-error", "trap"] {
        assert_typed(typed, &run_text(&st, &alice, &route, &format!("raise {typed} typed")).await, typed);
    }
    let own = run_text(&st, &alice, &route, r#"raise widget {"restact_failure":{"message":"x"}}"#).await;
    assert_eq!(own.json["restact_code"], "widget", "{}", own.text);
    assert_eq!(own.json.get("restact_failure"), None, "{}", own.text);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_custom_route_that_invokes_a_failing_verb_gets_the_fixed_sentence() {
    if js_runner().is_none() {
        return;
    }
    for how in [Failing::Js, Failing::Trap] {
        for (_name, st, _dir) in worlds() {
            let n = ns();
            let (a, c) = (format!("{n}a:run"), format!("{n}b:run"));
            deploy_failing(&st, &token("alice"), &a, how, &format!("{MARK}-a")).await;
            deploy_failing(&st, &token("alice"), &c, how.other(), &format!("{MARK}-other")).await;
            let handler = |route: String| -> crate::RouteHandler {
                Arc::new(move |rc: crate::RouteContext| {
                    match rc.exec.invoke(&route, Some(VerbKind::Action), &rc.principal, b"{}".to_vec()) {
                        Ok(_) => Err(crate::RouteError::new(500, "the verb did not fail")),
                        Err(e) => Err(crate::RouteError::new(502, format!("{}: {}", e.code, e.message))),
                    }
                })
            };
            let mut hb = crate::HostBuilder::new().register_route("GET", "/x/a", handler(a.clone())).register_route(
                "GET",
                "/x/b",
                handler(c.clone()),
            );
            let router = crate::build_router(st.clone(), hb.take_routes());
            let get = |uri: &'static str| {
                crate::tests::sec_principal_tests::rq(router.clone(), "GET", uri, None, &[], None, "")
            };
            let ra = get("/x/a").await;
            assert_eq!(ra.status, StatusCode::BAD_GATEWAY, "the handler saw the failure: {}", ra.text);
            assert!(ra.text.contains(how.status_and_code().1), "{}", ra.text);
            assert_no_runtime_text(&format!("custom route {how:?}"), &ra);
            assert_same("custom route", &ra, &get("/x/b").await);
        }
    }
}

#[tokio::test]
async fn a_throwing_hook_says_nothing_to_the_writer_and_keeps_its_text_in_the_log() {
    if js_runner().is_none() {
        return;
    }
    let st = state(Arc::new(MemStore::new()));
    let n = ns();
    let hook = format!("{n}/{{id}}:onCreate");
    let src = format!("function invoke(i){{ throw new Error(\"{MARK}-hook\"); }}");
    deploy_js(&st, &token("bob"), &hook, "&object=allow", &src).await;

    let logs = CaptureLayer::new();
    use tracing_subscriber::layer::SubscriberExt;
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(logs.clone()));
    tracing::callsite::rebuild_interest_cache();
    let r = stock(
        &st,
        "PUT",
        &format!("/act/{n}/1"),
        Some(&token("alice")),
        &[],
        Some(json!({"k": "v", "$policy": {"read": ["public"]}})),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    assert_no_runtime_text("the writer of a hooked object", &r);
    let lines: Vec<String> = logs
        .events()
        .iter()
        .filter_map(|e| e.fields.get("message").cloned())
        .filter(|m| m.starts_with("[hook "))
        .collect();
    assert!(lines.iter().any(|m| m.contains(MARK)), "the operator's line keeps the runtime's text: {lines:?}");
}

#[tokio::test]
async fn a_missing_script_blob_names_no_hash_even_to_the_owner() {
    if js_runner().is_none() {
        return;
    }
    let fault = FaultStore::new(Arc::new(MemStore::new()));
    let st = state(fault.clone());
    let route = format!("{}a:run", ns());
    let alice = token("alice");
    deploy_js(&st, &alice, &route, "", "function invoke(i){ return \"ok\"; }").await;
    let record = st.store.deployment(&route).expect("read").expect("record");
    let sha = record.source_sha256.expect("a script record names its source");
    // A second executor over the same store, since the first one holds the source in memory. The
    // blob goes after it has loaded the record, so the read at invoke is the one that fails.
    let st = state(fault.clone());
    fault.hide_blob(&sha);
    let logs = CaptureLayer::new();
    use tracing_subscriber::layer::SubscriberExt;
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(logs.clone()));
    tracing::callsite::rebuild_interest_cache();
    for (who, tok) in [("alice", &alice), ("bob", &token("bob"))] {
        let r = run(&st, Some(tok), &route).await;
        assert!(fault.injected() > 0, "{who}: the hidden blob was never read");
        assert!(r.status.is_server_error(), "{who}: {} {}", r.status, r.text);
        assert_eq!(r.json["restact_code"], "trap", "{who}: {}", r.text);
        assert_eq!(r.json["detail"], crate::failure::HOST_FAULT_DETAIL, "{who}: {}", r.text);
        assert!(!format!("{:?}{}", r.headers, r.text).contains(&sha[..12]), "{who}: {}", r.text);
        assert_eq!(r.json.get("restact_failure"), None, "{who}: {}", r.text);
    }
    // The operator still learns what failed.
    let lines: Vec<String> = logs.events().iter().filter_map(|e| e.fields.get("message").cloned()).collect();
    assert!(lines.iter().any(|l| l.contains("could not run a verb")), "nothing was logged: {lines:?}");
}

/// The host's own fault is logged once with its text, bounded; the component-ceiling refusal is
/// logged where the component is refused, not on every call.
#[test]
fn a_host_fault_log_line_is_bounded_and_skips_the_ceiling_refusal() {
    use tracing_subscriber::layer::SubscriberExt;
    let logs = CaptureLayer::new();
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(logs.clone()));
    tracing::callsite::rebuild_interest_cache();
    let answer = |text: String| crate::http_util::invoke_error_parts(crate::wasm_exec::InvokeError::Trap(text));
    let lines = || -> Vec<String> { logs.events().iter().filter_map(|e| e.fields.get("message").cloned()).collect() };

    let ceiling = crate::wasm_exec::component_charge::ceiling_detail(1 << 20);
    assert_eq!(answer(ceiling.clone()).2, ceiling);
    assert!(lines().is_empty(), "the ceiling refusal was logged again: {:?}", lines());

    let (_, _, detail) = answer(format!("{MARK}{}", "x".repeat(20_000)));
    assert_eq!(detail, crate::failure::HOST_FAULT_DETAIL);
    let lines = lines();
    assert!(lines.iter().any(|m| m.contains(MARK)), "the operator reads the text: {lines:?}");
    assert!(lines.iter().all(|m| m.len() <= 4096 + 256), "an unbounded log line: {}", lines[0].len());
}

#[test]
fn a_runtime_failure_prints_no_runtime_text() {
    for trapped in [true, false] {
        let e = crate::failure::runtime_failure(trapped, &format!("{MARK}-printed"));
        for shown in [format!("{e}"), format!("{e:?}")] {
            assert!(!shown.contains(MARK), "trapped={trapped}: {shown}");
        }
    }
}

/// The line an operator reads for `needle`: it holds the runtime's text, on one line, cut, with no
/// character that could reorder or split it.
#[track_caller]
fn assert_operator_line(logs: &CaptureLayer, needle: &str) {
    let lines: Vec<String> = logs.events().iter().filter_map(|e| e.fields.get("message").cloned()).collect();
    let failed: Vec<&String> = lines.iter().filter(|l| l.contains(needle)).collect();
    assert_eq!(failed.len(), 1, "one line for one failure: {lines:?}");
    let line = failed[0];
    assert!(line.contains(MARK) && line.contains("forged-second-line"), "the runtime's text is missing: {line}");
    assert!(!line.contains('\n') && !line.contains('\u{202e}'), "unescaped: {line:?}");
    assert!(line.len() <= 4096 + 512, "an unbounded log line of {} bytes", line.len());
}

/// A script that throws a long text with a line break and a reordering character in it.
fn throwing_hostile_text() -> String {
    format!("function invoke(i){{ throw new Error('{MARK}\\nforged-second-line\\u{{202e}}' + 'x'.repeat(20000)); }}")
}

/// A firing's verb runs in a worker, so the parent writes its line from what the reply carries.
#[tokio::test]
async fn an_isolating_host_logs_a_failed_firings_runtime_text() {
    use tracing_subscriber::layer::SubscriberExt;
    if js_runner().is_none() {
        return;
    }
    let Some((st, _dir)) = isolated_state() else { return };
    let alice = token("alice");
    let route = format!("{}:run", ns());
    deploy_js(&st, &alice, &route, "", &throwing_hostile_text()).await;
    let body = json!({"target": route, "intervalSeconds": 10});
    let made = stock(&st, "POST", "/act/schedules", Some(&alice), &[], Some(body)).await;
    assert_eq!(made.status, StatusCode::CREATED, "setup: {}", made.text);

    let logs = CaptureLayer::default();
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(logs.clone()));
    tracing::callsite::rebuild_interest_cache();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("clock").as_secs();
    assert_eq!(crate::registrations::fire_due_schedules(&st, now + 3600).await, 1, "setup: it fired");
    st.regs.firings_idle().await;
    assert_operator_line(&logs, "firing failed");
}

/// A data-plane write's hook runs in the parent, which writes the line itself.
#[tokio::test]
async fn an_isolating_host_logs_a_failed_hooks_runtime_text() {
    use tracing_subscriber::layer::SubscriberExt;
    if js_runner().is_none() {
        return;
    }
    let Some((st, _dir)) = isolated_state() else { return };
    let alice = token("alice");
    let n = ns();
    deploy_js(&st, &alice, &format!("{n}/{{id}}:onCreate"), "", &throwing_hostile_text()).await;

    let logs = CaptureLayer::default();
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(logs.clone()));
    tracing::callsite::rebuild_interest_cache();
    let put = stock(&st, "PUT", &format!("/act/{n}/1"), Some(&alice), &[], Some(json!({"k": 1}))).await;
    assert!(put.status.is_success(), "setup: {}", put.text);
    assert_operator_line(&logs, "[hook ");
}
