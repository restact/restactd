//! restact#1217: a lifecycle hook fired by a write inside a tree runs within what remains of
//! that tree's wall-clock deadline, not on a fresh one from its own wall. A hook fired by a plain
//! data-plane write has no enclosing tree and keeps its own wall.
//!
//! The hook is a JavaScript loop that works for 2 s by the clock and then writes a marker, so the
//! verdict is whether the marker exists. Needs the js-runner artifact: a test skips with a note when it is absent, and panics
//! when `RESTACT_REQUIRE_JS=1`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::store::Store;
use crate::tests::grants_tests::{backends, token, uniq, SECRET};
use crate::wasm_exec::WasmtimeExecutor;

const RUNNER_REL: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";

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
    let st = crate::tests::http_tests::mk_state(exec, Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    let st = Arc::new(st);
    crate::bootstrap::bootstrap_js_runner(&st, runner);
    st
}

async fn raw(
    st: &Arc<AppState>,
    method: &str,
    uri: &str,
    tok: &str,
    ctype: Option<&str>,
    body: &str,
) -> (StatusCode, String) {
    let mut b = Request::builder().method(method).uri(uri).header(header::AUTHORIZATION, format!("Bearer {tok}"));
    if let Some(c) = ctype {
        b = b.header(header::CONTENT_TYPE, c);
    }
    let resp = crate::grants::test_router(st)
        .oneshot(b.body(Body::from(body.to_string())).expect("request"))
        .await
        .expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    (status, String::from_utf8_lossy(&bytes).to_string())
}

async fn deploy(st: &Arc<AppState>, who: &str, route: &str, wall_ms: u64, src: &str) {
    let q = format!("verb={route}&kind=action&object=allow&lang=text/javascript&wall_ms={wall_ms}&fuel=100000000000");
    let (s, t) = raw(st, "POST", &format!("/act/modules?{q}"), who, Some("text/javascript"), src).await;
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
    let Some(bin) = crate::tests::delegation_stamp_tests::host_binary() else {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "restactd binary");
        return v;
    };
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn Store> = Arc::new(crate::store::FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
    crate::store::FsStore::open(crate::store::fs_store_root(dir.path())).unwrap().page_token_key(&[7u8; 32]).unwrap();
    let inner = WasmtimeExecutor::new(store.clone()).unwrap();
    let mut pe =
        crate::process_exec::ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
    pe.set_confinement(None);
    pe.with_test_compile_child();
    pe.set_exe(bin);
    pe.set_worker_timeout_ms(30_000);
    let exec: Arc<dyn crate::executors::Executor> = Arc::new(pe);
    let st = crate::tests::http_tests::mk_state(exec, Some(SECRET.to_vec()), Default::default());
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

/// A hook that works for 2 s by the clock, then writes `{mark}/done`. Cut by a 1 s enclosing
/// deadline it never writes; on its own 30 s wall it finishes. The marker, not the elapsed time, is
/// the verdict: an unbounded busy loop would end on its fuel after a machine-dependent time.
fn slow_hook(mark: &str) -> String {
    format!(
        r#"function invoke(i){{ var end = Date.now() + 2000; while (Date.now() < end) {{}} obj.setAt("{mark}/done", "k", "v"); return "ok"; }}"#
    )
}

/// Did the hook writing `mark` finish? It runs as bob, so bob owns and can read the marker.
async fn finished(st: &Arc<AppState>, mark: &str) -> bool {
    let (s, _) = raw(st, "GET", &format!("/act/{mark}/done"), &token("bob"), None, "").await;
    s.is_success()
}

/// An object, planted in the store, that hands public read down, so bob's hook runs for what alice
/// creates below it.
fn open_folder(st: &Arc<AppState>, path: &str) {
    let open = serde_json::json!(r#"{"read":["public"],"write":["public"],"delete":["owner"],"inherit":["read"]}"#);
    st.store.put_attrs(path, &[("$policy".to_string(), open)].into()).expect("plant the folder");
}

/// Control: a plain data-plane PUT (no enclosing tree) fires the slow hook, which finishes on its
/// own wall. Without it the cells below could pass on a hook that never ran, never wrote, or ran
/// out of fuel before its 2 s.
async fn assert_data_plane_hook_finishes(st: &Arc<AppState>, leg: &str) {
    let (alice, bob) = (token("alice"), token("bob"));
    let (ctl, mark) = (format!("hc{}", tag()), format!("mc{}", tag()));
    open_folder(st, &ctl);
    deploy(st, &bob, &format!("{ctl}/{{id}}:onCreate"), 30_000, &slow_hook(&mark)).await;
    let (s, _, _) = timed(st, "PUT", &format!("/act/{ctl}/1"), &alice, r#"{"k":"v"}"#).await;
    assert!(s.is_success(), "{leg}: control PUT: {s}");
    assert!(finished(st, &mark).await, "{leg}: control: a data-plane hook did not finish on its own wall");
}

/// The root waited on its hook until its own 1 s wall, and the hook did not finish.
async fn assert_cut_at_root_wall(
    st: &Arc<AppState>,
    leg: &str,
    what: &str,
    mark: &str,
    s: StatusCode,
    body: &str,
    took: Duration,
) {
    assert!(took >= Duration::from_millis(700), "{leg}: {what}: ended before the root's wall ({took:?}): {s} {body}");
    assert!(
        !finished(st, mark).await,
        "{leg}: {what}: the hook ran past the root's 1000 ms wall to its 2 s write ({took:?}): {s} {body}"
    );
}

/// Hook fired by a FOREIGN `obj.setAt` inside the root (default consistency: the write happens
/// during the guest run, before the frame's commit).
#[tokio::test]
async fn a_hook_fired_by_a_foreign_write_in_the_tree_is_bounded_by_the_trees_deadline() {
    let Some(runner) = have_runner() else { return };
    for (leg, st, _keep) in legs(&runner) {
        eprintln!("leg: {leg}");
        assert_data_plane_hook_finishes(&st, &leg).await;
        let (alice, bob) = (token("alice"), token("bob"));
        let (t, mark) = (tag(), format!("mk{}", tag()));
        let obj = format!("hk{t}");
        open_folder(&st, &obj);
        let root_src = format!(r#"function invoke(i){{ obj.setAt("{obj}/x1", "k", "v"); return "wrote"; }}"#);
        deploy(&st, &bob, &format!("{obj}/{{id}}:onCreate"), 30_000, &slow_hook(&mark)).await;
        deploy(&st, &alice, &format!("rt{t}:go"), 1_000, &root_src).await;
        let (s, body, took) = timed(&st, "POST", &format!("/act/rt{t}:go"), &alice, "").await;
        assert_cut_at_root_wall(&st, &leg, "foreign setAt", &mark, s, &body, took).await;
    }
}

/// Hook fired by the root's BOUND `obj.set`, which is buffered and persisted at the frame's commit
/// (`persist_object_data_checked`), so the hook fires from inside the commit. The first half is a
/// control for this path: the same shape with a roomy root wall lets the hook finish.
#[tokio::test]
async fn a_hook_fired_by_a_bound_write_at_commit_is_bounded_by_the_trees_deadline() {
    let Some(runner) = have_runner() else { return };
    for (leg, st, _keep) in legs(&runner) {
        eprintln!("leg: {leg}");
        let (alice, bob) = (token("alice"), token("bob"));
        let src = r#"function invoke(i){ obj.set("k", "v"); return "wrote"; }"#;

        let (ctl, mark) = (format!("bc{}", tag()), format!("mb{}", tag()));
        open_folder(&st, &ctl);
        deploy(&st, &bob, &format!("{ctl}/{{id}}:onCreate"), 30_000, &slow_hook(&mark)).await;
        deploy(&st, &alice, &format!("{ctl}/{{id}}:go"), 30_000, src).await;
        let (s, body, _) = timed(&st, "POST", &format!("/act/{ctl}/1:go"), &alice, "").await;
        assert!(s.is_success(), "{leg}: bound-write control: {s} {body}");
        assert!(
            finished(&st, &mark).await,
            "{leg}: bound-write control: the commit hook did not finish under a roomy root wall"
        );

        let (obj, mark) = (format!("hb{}", tag()), format!("mk{}", tag()));
        open_folder(&st, &obj);
        deploy(&st, &bob, &format!("{obj}/{{id}}:onCreate"), 30_000, &slow_hook(&mark)).await;
        deploy(&st, &alice, &format!("{obj}/{{id}}:go"), 1_000, src).await;
        let (s, body, took) = timed(&st, "POST", &format!("/act/{obj}/1:go"), &alice, "").await;
        assert_cut_at_root_wall(&st, &leg, "bound set at commit", &mark, s, &body, took).await;
    }
}
