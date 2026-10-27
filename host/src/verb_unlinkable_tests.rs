//! restact#626: a verb whose STORED component no longer links against the host's world (a host
//! upgrade or interface change since it was deployed, or a record from before link-at-deploy) is
//! reported for what it is.
//!
//! * Invoking it answers `500` with `restact_code` `verb-unlinkable`; the detail names the verb
//!   route and the import that does not link, and never says the guest trapped (it never ran).
//! * The link failure is remembered per component: later calls answer the same way without
//!   loading the component again.
//! * The verb stays listed in discovery with its descriptor unchanged.
//! * One operator log line per unlinkable verb, prefixed `verb-unlinkable:`, naming the route and
//!   the import. A removed interface is known from the stored import names, so it is logged at
//!   boot; a changed signature is only known by linking, so it is logged on the first call.
//!   Never once per call.
//! * Both executor backends answer alike; the in-process backend runs over Mem, Fs and (with
//!   `RESTACT_DATABASE_URL`) PostgreSQL, the process-isolation backend over Fs.
//!
//! The unlinkable record is written to the store directly, because deploy now refuses it.
//!
//! Run with `CARGO_BUILD_JOBS=3 cargo test -p restactd verb_unlinkable -- --test-threads=2`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::auth::Principal;
use crate::executors::Executor;
use crate::grants_tests::{backends, state_on, uniq};
use crate::process_exec::ProcessExecutor;
use crate::store::{sha256_hex, FsStore, Store};
use crate::wasm_exec::{Limits, WasmtimeExecutor};
use crate::AppState;

/// An interface the host no longer defines, imported by an otherwise valid verb. It declares a
/// function, as a real interface does (the linker accepts an import whose instance type is empty).
const REMOVED_IMPORT: &str = "rest-act:plugin/retired@0.1.0";
/// An interface the host still defines, imported with a signature it does not have.
const CHANGED_IMPORT: &str = "rest-act:plugin/host@0.1.0";

struct Case {
    label: &'static str,
    /// The import named in the stored manifest, and expected in the detail and the log line.
    import: &'static str,
    wasm: Vec<u8>,
    /// Whether the stored import NAMES alone show it cannot link (so the boot log can say so).
    known_at_boot: bool,
}

fn cases() -> Vec<Case> {
    vec![
        Case {
            label: "removed interface",
            import: REMOVED_IMPORT,
            wasm: crate::link_at_deploy_tests::verb_component(&format!(r#"(import "{REMOVED_IMPORT}" (instance (export "gone" (func))))"#)),
            known_at_boot: true,
        },
        Case {
            label: "changed signature",
            import: CHANGED_IMPORT,
            wasm: crate::link_at_deploy_tests::verb_component(&format!(
                r#"(import "{CHANGED_IMPORT}" (instance (export "log" (func (param "x" u32)))))"#
            )),
            known_at_boot: false,
        },
    ]
}

/// A short alphanumeric tag, unique per call, so routes never collide on a shared database.
fn tag() -> String {
    uniq("ul").chars().filter(char::is_ascii_alphanumeric).collect()
}

/// Write the component and a deployment record for `route` straight into `store`.
fn seed(store: &dyn Store, route: &str, case: &Case) {
    let sha = sha256_hex(&case.wasm);
    store.put_blob(&sha, &case.wasm).unwrap();
    let lim = Limits::default();
    let rec: crate::store::DeploymentRecord = serde_json::from_value(json!({
        "route": route, "kind": "function", "sha256": sha, "fuel": lim.fuel,
        "memory_bytes": lim.memory_bytes, "wall_clock_ms": lim.wall_clock_ms,
        "owner": "anonymous", "imports": [case.import],
    }))
    .unwrap();
    store.put_deployment(&rec).unwrap();
}

/// Invoke and map the failure the way the HTTP layer does: (status, restact_code, detail).
fn call(exec: &dyn Executor, route: &str) -> (u16, String, String) {
    match exec.invoke(route, None, &Principal::anonymous(), Vec::new()) {
        Ok(b) => panic!("{route}: an unlinkable verb must not run, got {:?}", String::from_utf8_lossy(&b)),
        Err(e) => {
            let (s, code, detail) = crate::http_util::invoke_error_parts(e);
            (s.as_u16(), code, detail)
        }
    }
}

fn assert_unlinkable(got: &(u16, String, String), route: &str, case: &Case, ctx: &str) {
    let (status, code, detail) = got;
    assert_eq!((*status, code.as_str()), (500, "verb-unlinkable"), "{ctx}: {code}: {detail}");
    assert!(detail.contains(route), "{ctx}: the detail names the verb route `{route}`: {detail}");
    assert!(detail.contains(case.import.split('@').next().unwrap()), "{ctx}: the detail names the import `{}`: {detail}", case.import);
    assert!(!detail.to_lowercase().contains("trapped"), "{ctx}: the guest never ran, so it did not trap: {detail}");
}

/// The in-process executor over each store backend, with the unlinkable record already stored.
fn each_inprocess_backend(case: &Case, mut f: impl FnMut(&str, &str, Arc<dyn Store>)) {
    for be in backends() {
        let route = format!("{}:probe", tag());
        seed(be.store.as_ref(), &route, case);
        f(&format!("{}/{}", be.name, case.label), &route, be.store.clone());
    }
}

/// An Fs data directory and the process-isolation executor over it (the worker opens the same
/// directory as its own store). Returns (store, in-process executor, process executor, keep-alive).
fn process_over_fs(
    case: &Case,
    route: &str,
) -> (Arc<dyn Store>, Arc<dyn Executor>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let fs = Arc::new(FsStore::open(dir.path()).unwrap());
    fs.page_token_key(&[7u8; 32]).expect("page-token key");
    seed(fs.as_ref(), route, case);
    let store: Arc<dyn Store> = fs;
    let inner = WasmtimeExecutor::new(store.clone()).unwrap();
    let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
    pe.set_exe(crate::delegation_stamp_tests::host_binary().expect("restactd binary"));
    (store, Arc::new(pe), dir)
}

// ---- 1. the answer ---------------------------------------------------------------------------

#[test]
fn invoking_a_stored_verb_that_no_longer_links_is_500_verb_unlinkable() {
    for case in cases() {
        each_inprocess_backend(&case, |ctx, route, store| {
            let exec = WasmtimeExecutor::new(store).unwrap();
            assert_unlinkable(&call(&exec, route), route, &case, ctx);
        });
    }
}

#[test]
fn process_isolation_answers_the_same_500_verb_unlinkable() {
    for case in cases() {
        let route = format!("{}:probe", tag());
        let (_store, exec, _keep) = process_over_fs(&case, &route);
        let ctx = format!("process-isolation/{}", case.label);
        assert_unlinkable(&call(exec.as_ref(), &route), &route, &case, &ctx);
        assert_unlinkable(&call(exec.as_ref(), &route), &route, &case, &format!("{ctx} (second call)"));
    }
}

// ---- 2. cached: no second load ---------------------------------------------------------------

fn loads(e: &WasmtimeExecutor) -> u64 {
    let s = e.compile_cache_stats();
    s.hits + s.misses
}

/// A compile-cache config rooted in a fresh private directory; every component load is then
/// counted as a hit or a miss.
fn cache_cfg(dir: &std::path::Path) -> crate::compile_cache::CompileCacheConfig {
    let root = dir.join("cc");
    let root_s = root.to_str().unwrap().to_string();
    crate::compile_cache::CompileCacheConfig::resolve(move |k: &str| {
        (k == "RESTACT_COMPILE_CACHE_DIR").then(|| root_s.clone())
    })
    .expect("resolve is not fatal")
    .expect("a fresh private root enables the disk cache")
}

#[test]
fn a_link_failure_is_remembered_so_later_calls_load_nothing_more() {
    for case in cases() {
        let data = tempfile::tempdir().unwrap();
        let cc = tempfile::tempdir().unwrap();
        let store: Arc<dyn Store> = Arc::new(FsStore::open(data.path()).unwrap());
        let route = format!("{}:probe", tag());
        seed(store.as_ref(), &route, &case);
        let exec = WasmtimeExecutor::new_with_compile_cache(store, Some(cache_cfg(cc.path()))).unwrap();
        let ctx = case.label;
        let first = call(&exec, &route);
        assert_unlinkable(&first, &route, &case, ctx);
        let after_first = loads(&exec);
        if !case.known_at_boot {
            assert!(after_first >= 1, "{ctx}: linking a changed signature must load the component once (the probe is live)");
        }
        for n in 2..=3 {
            let again = call(&exec, &route);
            assert_eq!(again, first, "{ctx}: call {n} answers the same");
            assert_eq!(loads(&exec), after_first, "{ctx}: call {n} must not load or link the component again");
        }
    }
}

// ---- 3. discovery ----------------------------------------------------------------------------

/// What discovery shows for `route`: everything but the limits object, which has no equality.
fn descriptor(exec: &dyn Executor, route: &str) -> String {
    let d = exec.descriptors().into_iter().find(|d| d.route == route).unwrap_or_else(|| panic!("{route} is not in discovery"));
    format!(
        "{} {} {:?} {:?} {:?} {} {}{}{}{}",
        d.route, d.name, d.kind, d.imports, d.allowed_calls, d.source_media_type,
        d.granted_compose as u8, d.granted_data as u8, d.granted_event as u8, d.granted_llm as u8
    )
}

#[test]
fn an_unlinkable_verb_stays_listed_with_its_descriptor_unchanged() {
    for case in cases() {
        each_inprocess_backend(&case, |ctx, route, store| {
            let exec = WasmtimeExecutor::new(store).unwrap();
            let before = descriptor(&exec, route);
            assert!(before.contains(case.import), "{ctx}: the descriptor carries the stored import: {before}");
            assert_unlinkable(&call(&exec, route), route, &case, ctx);
            assert_eq!(descriptor(&exec, route), before, "{ctx}: a failed invocation leaves the descriptor alone");
            assert!(exec.resolve_kind(route).is_some(), "{ctx}: still resolves");
        });
    }
}

async fn http(st: &Arc<AppState>, uri: &str) -> (StatusCode, Value, String) {
    let r = Request::builder().method("GET").uri(uri).header(header::ACCEPT, "application/json").body(Body::empty()).unwrap();
    let resp = crate::grants::test_router(st).oneshot(r).await.expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8_lossy(&bytes).to_string();
    (status, serde_json::from_str(&text).unwrap_or(Value::Null), text)
}

#[tokio::test]
async fn http_get_of_an_unlinkable_verb_is_a_500_problem_and_discovery_still_lists_it() {
    for case in cases() {
        for be in backends() {
            let route = format!("{}:probe", tag());
            seed(be.store.as_ref(), &route, &case);
            let st = state_on(be.store.clone());
            let ctx = format!("{}/{}", be.name, case.label);
            let (s, body, text) = http(&st, &format!("/v1/{route}")).await;
            assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR, "{ctx}: {text}");
            assert_eq!(body["restact_code"], "verb-unlinkable", "{ctx}: {text}");
            let detail = body["detail"].as_str().unwrap_or_default();
            assert!(detail.contains(&route) && !detail.to_lowercase().contains("trapped"), "{ctx}: {text}");
            let (s, _, disc) = http(&st, "/.well-known/restact").await;
            assert_eq!(s, StatusCode::OK, "{ctx}");
            assert!(disc.contains(&route), "{ctx}: discovery still lists the verb");
        }
    }
}

// ---- 4. one log line per verb ----------------------------------------------------------------

/// Run `f` under a subscriber that writes every event's formatted message to a buffer, and
/// return that text.
fn logged<T>(f: impl FnOnce() -> T) -> (T, String) {
    use std::sync::Mutex;
    use tracing_subscriber::layer::SubscriberExt as _;
    #[derive(Clone)]
    struct Buf(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mk = {
        let buf = buf.clone();
        move || Buf(buf.clone())
    };
    let layer = tracing_subscriber::fmt::layer().with_ansi(false).with_writer(mk);
    let out = tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), f);
    let text = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
    (out, text)
}

fn lines_for<'a>(text: &'a str, route: &str) -> Vec<&'a str> {
    text.lines().filter(|l| l.contains("verb-unlinkable:") && l.contains(route)).collect()
}

#[test]
fn each_unlinkable_verb_is_logged_once_at_boot_or_on_its_first_failed_link_never_per_call() {
    for case in cases() {
        each_inprocess_backend(&case, |ctx, route, store| {
            let (exec, boot) = logged(|| WasmtimeExecutor::new(store).unwrap());
            let at_boot = lines_for(&boot, route);
            if case.known_at_boot {
                assert_eq!(at_boot.len(), 1, "{ctx}: the stored import names show it cannot link, so boot logs it once: {boot}");
                let l = at_boot[0];
                assert!(l.contains(case.import.split('@').next().unwrap()), "{ctx}: the line names the import: {l}");
            } else {
                assert!(at_boot.is_empty(), "{ctx}: the host does not link at boot, so a changed signature is not yet logged: {boot}");
            }
            let (_, calls) = logged(|| {
                for _ in 0..3 {
                    call(&exec, route);
                }
            });
            let in_calls = lines_for(&calls, route);
            let expected = if case.known_at_boot { 0 } else { 1 };
            assert_eq!(in_calls.len(), expected, "{ctx}: three calls log {expected} line(s) in total, not one per call: {calls}");
            if let Some(l) = in_calls.first() {
                assert!(l.contains(case.import.split('@').next().unwrap()), "{ctx}: the line names the import: {l}");
            }
        });
    }
}
