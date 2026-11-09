//! restact#1217: a lifecycle hook fired by a write inside a tree runs within what remains of
//! that tree's wall-clock deadline, not on a fresh one from its own wall. A hook fired by a plain
//! data-plane write has no enclosing tree and keeps its own wall.
//!
//! The hook is a JavaScript busy loop with its fuel limit raised to the ceiling, so only a wall can
//! end it. Needs the js-runner artifact: a test skips with a note when it is absent, and panics
//! when `RESTACT_REQUIRE_JS=1`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::grants_tests::{backends, token, uniq, SECRET};
use crate::store::Store;
use crate::wasi_wall_tests::MARGIN;
use crate::wasm_exec::WasmtimeExecutor;

const RUNNER_REL: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";
const SPIN: &str = "function invoke(i){ var n = 0; while (true) { n++; } }";

fn have_runner() -> Option<String> {
    let p = std::env::var("RESTACT_JS_RUNNER_WASM")
        .ok()
        .filter(|p| !p.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(RUNNER_REL));
    if p.exists() {
        return Some(p.to_string_lossy().into_owned());
    }
    if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
        panic!("RESTACT_REQUIRE_JS=1 but js-runner unavailable at {}", p.display());
    }
    eprintln!("  (skip) js-runner unavailable");
    None
}

fn state(store: Arc<dyn Store>, runner: &str) -> Arc<AppState> {
    let exec = Arc::new(WasmtimeExecutor::new(store.clone()).expect("executor"));
    let st = crate::http_tests::mk_state(exec, Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    let st = Arc::new(st);
    crate::bootstrap::bootstrap_js_runner(&st, runner);
    st
}

async fn raw(st: &Arc<AppState>, method: &str, uri: &str, tok: &str, ctype: Option<&str>, body: &str) -> (StatusCode, String) {
    let mut b = Request::builder().method(method).uri(uri).header(header::AUTHORIZATION, format!("Bearer {tok}"));
    if let Some(c) = ctype {
        b = b.header(header::CONTENT_TYPE, c);
    }
    let resp = crate::grants::test_router(st).oneshot(b.body(Body::from(body.to_string())).expect("request")).await.expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    (status, String::from_utf8_lossy(&bytes).to_string())
}

async fn deploy(st: &Arc<AppState>, who: &str, route: &str, wall_ms: u64, src: &str) {
    let q = format!("verb={route}&kind=action&object=allow&lang=text/javascript&wall_ms={wall_ms}&fuel=100000000000");
    let (s, t) = raw(st, "POST", &format!("/v1/modules?{q}"), who, Some("text/javascript"), src).await;
    assert_eq!(s, StatusCode::CREATED, "deploy {route}: {t}");
}

async fn timed(st: &Arc<AppState>, method: &str, uri: &str, tok: &str, body: &str) -> (StatusCode, String, Duration) {
    let t = Instant::now();
    let (s, b) = raw(st, method, uri, tok, Some("application/json"), body).await;
    (s, b, t.elapsed())
}

type Leg = (String, Arc<AppState>, Box<dyn std::any::Any>);

/// In-process legs (one per store) and a process-isolation leg (the hook fires inside the worker).
/// The third member keeps each leg's backing store or directory alive.
fn legs(runner: &str) -> Vec<Leg> {
    let mut v: Vec<Leg> = Vec::new();
    for b in backends() {
        let st = state(b.store.clone(), runner);
        v.push((format!("in-process/{}", b.name), st, Box::new(b)));
    }
    let Some(bin) = crate::delegation_stamp_tests::host_binary() else {
        crate::require_artifact::missing(crate::require_artifact::Artifact::Demo, "restactd binary");
        return v;
    };
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn Store> = Arc::new(crate::store::FsStore::open(dir.path()).unwrap());
    crate::store::FsStore::open(dir.path()).unwrap().page_token_key(&[7u8; 32]).unwrap();
    let inner = WasmtimeExecutor::new(store.clone()).unwrap();
    let mut pe = crate::process_exec::ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
    pe.set_exe(bin);
    pe.set_worker_timeout_ms(30_000);
    let exec: Arc<dyn crate::executors::Executor> = Arc::new(pe);
    let st = crate::http_tests::mk_state(exec, Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    let st = Arc::new(st);
    crate::bootstrap::bootstrap_js_runner(&st, runner);
    v.push(("process-isolation".to_string(), st, Box::new(dir)));
    v
}

fn tag() -> String {
    uniq("h").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase()
}

/// Control: a plain data-plane PUT (no enclosing tree) fires a spinning hook with its own 1.5 s
/// wall and runs to that wall, so the hook fires and spins until a wall ends it. Without it the
/// bounded cells below could pass on a hook that never ran.
async fn assert_hook_runs_to_its_own_wall(st: &Arc<AppState>, leg: &str) {
    let (alice, bob) = (token("alice"), token("bob"));
    let ctl = format!("hc{}", tag());
    deploy(st, &bob, &format!("{ctl}/{{id}}:onCreate"), 1_500, SPIN).await;
    let (s, _, took) = timed(st, "PUT", &format!("/v1/{ctl}/1"), &alice, r#"{"k":"v"}"#).await;
    assert!(s.is_success(), "{leg}: control PUT: {s}");
    assert!(took >= Duration::from_millis(1_000), "{leg}: control: the hook did not run to its own wall ({took:?}); it is not firing");
}

fn assert_cut_at_root_wall(leg: &str, what: &str, s: StatusCode, body: &str, took: Duration) {
    assert!(took < MARGIN, "{leg}: {what}: the root's 1000 ms wall did not bound the hook fired by its write ({took:?}, hook wall 30 s): {s} {body}");
    assert!(took >= Duration::from_millis(700), "{leg}: {what}: ended before the root's wall ({took:?}): {s} {body}");
}

/// Hook fired by a FOREIGN `obj.setAt` inside the root (default consistency: the write happens
/// during the guest run, before the frame's commit).
#[tokio::test]
async fn a_hook_fired_by_a_foreign_write_in_the_tree_is_bounded_by_the_trees_deadline() {
    let Some(runner) = have_runner() else { return };
    for (leg, st, _keep) in legs(&runner) {
        eprintln!("leg: {leg}");
        let (alice, bob) = (token("alice"), token("bob"));
        let t = tag();
        let obj = format!("hk{t}");
        let root_src = format!(r#"function invoke(i){{ obj.setAt("{obj}/x1", "k", "v"); return "wrote"; }}"#);
        deploy(&st, &bob, &format!("{obj}/{{id}}:onCreate"), 30_000, SPIN).await;
        deploy(&st, &alice, &format!("rt{t}:go"), 1_000, &root_src).await;
        assert_hook_runs_to_its_own_wall(&st, &leg).await;
        let (s, body, took) = timed(&st, "POST", &format!("/v1/rt{t}:go"), &alice, "").await;
        assert_cut_at_root_wall(&leg, "foreign setAt", s, &body, took);
    }
}

/// Hook fired by the root's BOUND `obj.set`, which is buffered and persisted at the frame's commit
/// (`persist_object_data_checked`), so the hook fires from inside the commit. The first half is a
/// control for this path: the same shape with a roomy root wall and a 1.5 s hook runs to the
/// hook's wall, so the bound below is the enclosing deadline and not a hook that never fired.
#[tokio::test]
async fn a_hook_fired_by_a_bound_write_at_commit_is_bounded_by_the_trees_deadline() {
    let Some(runner) = have_runner() else { return };
    for (leg, st, _keep) in legs(&runner) {
        eprintln!("leg: {leg}");
        let (alice, bob) = (token("alice"), token("bob"));
        let src = r#"function invoke(i){ obj.set("k", "v"); return "wrote"; }"#;

        let ctl = format!("bc{}", tag());
        deploy(&st, &bob, &format!("{ctl}/{{id}}:onCreate"), 1_500, SPIN).await;
        deploy(&st, &alice, &format!("{ctl}/{{id}}:go"), 30_000, src).await;
        let (s, body, took) = timed(&st, "POST", &format!("/v1/{ctl}/1:go"), &alice, "").await;
        assert!(took >= Duration::from_millis(1_000), "{leg}: bound-write control: the commit hook did not run ({took:?}): {s} {body}");

        let obj = format!("hb{}", tag());
        deploy(&st, &bob, &format!("{obj}/{{id}}:onCreate"), 30_000, SPIN).await;
        deploy(&st, &alice, &format!("{obj}/{{id}}:go"), 1_000, src).await;
        let (s, body, took) = timed(&st, "POST", &format!("/v1/{obj}/1:go"), &alice, "").await;
        assert_cut_at_root_wall(&leg, "bound set at commit", s, &body, took);
    }
}
