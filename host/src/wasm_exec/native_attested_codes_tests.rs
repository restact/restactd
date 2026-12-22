//! A native verb attests neither `quota` nor `timeout` (ADR-0147, ADR-0052): both are tracked by another part of the
//! host, so a handler that returns one is judged like an uploaded verb that returns a reserved code -- `invalid-input`
//! naming it, no host status, no `Retry-After` -- unless the host's own quota or deadline machinery raised that code in
//! the tree. Every other code a native returns stays the host's word.
//!
//! These run the same `invoke` path a Wasm frame does; `scripts/verb-contract-test.sh` covers the uploaded verbs.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::policy::Policy;
use crate::store::MemStore;

fn alice() -> Principal {
    Principal { subject: Some("alice".into()), ..Default::default() }
}

fn exec_with(store: MemStore) -> WasmtimeExecutor {
    let store: Arc<dyn crate::store::Store> = Arc::new(store);
    WasmtimeExecutor::new(store).expect("executor")
}

fn spec() -> NativeVerbSpec {
    NativeVerbSpec::new(VerbKind::Action, Policy::default_for("alice"))
}

/// A native that returns `code` with no host machinery behind it.
fn register_returning(e: &WasmtimeExecutor, route: &str, code: &'static str) {
    let handler: NativeHandler = Arc::new(move |_ctx: &mut NativeCtx| {
        Err(InvocationError { code: code.to_string(), message: format!("handler says {code}") })
    });
    e.register_native_verb(route, spec(), handler);
}

/// A native granted composition of `target` that returns whatever the composed call returns.
fn register_relaying(
    e: &WasmtimeExecutor,
    route: &str,
    target: &'static str,
    wall_ms: Option<u64>,
    sleep_first_ms: u64,
) {
    let handler: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
        std::thread::sleep(std::time::Duration::from_millis(sleep_first_ms));
        ctx.compose(target, Vec::new())
    });
    let mut s = spec();
    s.granted_compose = true;
    // A composed child's grants are attenuated by its caller's, so the relay holds the data grant its target needs.
    s.granted_data = true;
    s.imports = vec!["rest-act:plugin/object@0.1.0".to_string()];
    s.allowed_calls.insert(format!("*:{}", target.rsplit_once(':').unwrap().1));
    if let Some(ms) = wall_ms {
        s.limits.wall_clock_ms = ms;
    }
    e.register_native_verb(route, s, handler);
}

fn run(e: &WasmtimeExecutor, route: &str) -> Result<Vec<u8>, InvokeError> {
    e.invoke(route, Some(VerbKind::Action), &alice(), Vec::new())
}

/// What the caller is told: status, `Retry-After`, and the code and detail of the problem body.
async fn answer(route: &str, err: InvokeError) -> (u16, Option<String>, String, String) {
    let resp = crate::http_util::invoke_error_to_problem(route, err);
    let status = resp.status().as_u16();
    let retry = resp.headers().get("retry-after").map(|v| v.to_str().unwrap().to_string());
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.expect("body");
    let v: serde_json::Value = serde_json::from_slice(&bytes).expect("a problem body");
    let field = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or_default().to_string();
    (
        status,
        retry,
        if v.get("restact_code").is_some() { field("restact_code") } else { field("code") },
        field("detail"),
    )
}

fn answer_now(route: &str, err: InvokeError) -> (u16, Option<String>, String, String) {
    tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(answer(route, err))
}

#[test]
fn a_native_returning_quota_with_none_raised_answers_invalid_input_not_429() {
    let e = exec_with(MemStore::new());
    register_returning(&e, "fq/{id}:go", "quota");
    let err = run(&e, "fq/1:go").expect_err("a forged quota is refused");
    let (status, retry, code, detail) = answer_now("fq/1:go", err);
    assert_eq!(code, "invalid-input", "{detail}");
    assert!(detail.contains("quota"), "the refusal names the code it refused: {detail}");
    assert_eq!(status, 422, "no host status for a forged quota");
    assert_eq!(retry, None, "no Retry-After for a forged quota");
}

#[test]
fn a_native_returning_timeout_with_no_wall_expiry_answers_invalid_input_not_504() {
    let e = exec_with(MemStore::new());
    register_returning(&e, "ft/{id}:go", "timeout");
    let err = run(&e, "ft/1:go").expect_err("a forged timeout is refused");
    let (status, _, code, detail) = answer_now("ft/1:go", err);
    assert_eq!(code, "invalid-input", "{detail}");
    assert!(detail.contains("timeout"), "the refusal names the code it refused: {detail}");
    assert_eq!(status, 422, "a forged timeout is not a 504");
}

#[test]
fn a_native_returning_request_in_flight_answers_invalid_input_not_409() {
    let e = exec_with(MemStore::new());
    register_returning(&e, "fr/{id}:go", "request-in-flight");
    let err = run(&e, "fr/1:go").expect_err("a forged request-in-flight is refused");
    let (status, retry, code, detail) = answer_now("fr/1:go", err);
    assert_eq!(code, "invalid-input", "{detail}");
    assert!(detail.contains("request-in-flight"), "the refusal names the code it refused: {detail}");
    assert_eq!((status, retry), (422, None));
}

/// A composed native is judged at its own boundary, so a forged code never reaches its caller as the host's.
#[test]
fn a_composed_native_that_forges_quota_or_timeout_is_refused_at_its_boundary() {
    for code in ["quota", "timeout"] {
        let e = exec_with(MemStore::new());
        register_returning(&e, "fc/{id}:leaf", code);
        let seen: Arc<std::sync::Mutex<Option<(String, String)>>> = Default::default();
        let s2 = seen.clone();
        let root: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
            let r = ctx.compose("fc/1:leaf", Vec::new());
            if let Err(err) = &r {
                *s2.lock().unwrap() = Some((err.code.clone(), err.message.clone()));
            }
            r
        });
        let mut s = spec();
        s.granted_compose = true;
        s.allowed_calls.insert("*:leaf".to_string());
        e.register_native_verb("fc/{id}:root", s, root);
        let err = run(&e, "fc/1:root").expect_err("the forged code does not pass through the composition");
        let (status, retry, answered, detail) = answer_now("fc/1:root", err);
        let (child_code, _) = seen.lock().unwrap().clone().expect("the compose failed");
        assert_eq!(
            child_code, "invalid-input",
            "{code}: the caller of the composed native reads a refusal, not the forged code"
        );
        assert_eq!((status, answered.as_str(), retry), (422, "invalid-input", None), "{code}: {detail}");
    }
}

/// A quota the host really raised in the tree survives a native that returns it: the composed native's commit hits the
/// per-owner object cap, and the parent returns that error.
#[test]
fn a_native_returning_a_quota_the_host_raised_in_its_tree_keeps_429() {
    let e = exec_with(MemStore::with_caps(Some(1), None));
    let mut attrs = crate::store::Attrs::new();
    attrs.insert("$owner".into(), serde_json::json!("alice"));
    e.ctx.store.put_attrs("held/1", &attrs).expect("seed the one object the cap allows");

    let writer: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
        ctx.set("k", "v")?;
        Ok(b"done".to_vec())
    });
    let mut ws = spec();
    ws.granted_data = true;
    ws.imports = vec!["rest-act:plugin/object@0.1.0".to_string()];
    e.register_native_verb("wq/{id}:w", ws, writer);
    register_relaying(&e, "rq/{id}:root", "wq/1:w", None, 0);

    let err = run(&e, "rq/1:root").expect_err("the creation is over the object cap");
    let (status, _, code, detail) = answer_now("rq/1:root", err);
    assert_eq!((status, code.as_str()), (429, "quota"), "a real quota keeps its code and status: {detail}");
}

/// A wall expiry the host really raised keeps `timeout`/504: the root's deadline passes, so the composed native is refused.
#[test]
fn a_native_returning_a_timeout_the_deadline_raised_in_its_tree_keeps_504() {
    let e = exec_with(MemStore::new());
    e.register_native_verb("wt/{id}:leaf", spec(), Arc::new(|_ctx: &mut NativeCtx| Ok(b"late".to_vec())));
    register_relaying(&e, "rt/{id}:root", "wt/1:leaf", Some(30), 150);
    let err = run(&e, "rt/1:root").expect_err("the tree's deadline passed before the composed call");
    let (status, _, code, detail) = answer_now("rt/1:root", err);
    assert_eq!((status, code.as_str()), (504, "timeout"), "a real wall expiry keeps its code and status: {detail}");
}

/// Only `quota` and `timeout` are tracked elsewhere; every other code is still the native's word, status and detail.
#[test]
fn every_other_code_a_native_returns_keeps_its_status_and_detail() {
    for (code, want) in
        [("forbidden", 403), ("unavailable", 503), ("invalid-input", 422), ("conflict", 409), ("not-found", 404)]
    {
        let e = exec_with(MemStore::new());
        register_returning(&e, "ok/{id}:go", code);
        let err = run(&e, "ok/1:go").expect_err("the native's refusal");
        let (status, _, answered, detail) = answer_now("ok/1:go", err);
        assert_eq!((status, answered.as_str()), (want, code), "{detail}");
        assert!(detail.contains(&format!("handler says {code}")), "{code} keeps the handler's own detail: {detail}");
    }
}
