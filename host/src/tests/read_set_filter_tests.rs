//! The filter behind `Restact-Read-Set` reads the store once per recorded path (restactd#2692). Those reads
//! belong to the run: on the blocking pool, under the wasm permit the call already holds, and never refused
//! once the verb has run.
//!
//! Needs the JS runner: skips with a note when absent, panics when `RESTACT_REQUIRE_JS=1`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;

use crate::http_verb::HttpVerbsConfig;
use crate::read_limiter::ReadLimiter;
use crate::tests::registration_blocking_tests::{have_runner, uniq, LEGS};
use crate::tests::registration_read_blocking_tests::{raw_h, rfx, RFx};
use crate::wasm_exec::{NativeHandler, NativeVerbSpec, VerbKind};

const INVOKE: &str = r#"function invoke(i){ return JSON.stringify(obj.getAt("PATH", "k")); }"#;
const HANDLE: &str = r#"function handle(i){ return {body: JSON.stringify(obj.getAt("PATH", "k"))}; }"#;

/// How a verb that answers a view is deployed. An uploaded action that declares the view type is refused,
/// so the actions here are native ones.
#[derive(Clone, Copy)]
enum Verb {
    Upload(&'static str, &'static str),
    NativeAction,
}

/// (name, method, verb, idempotency key)
const RUNS: [(&str, &str, Verb, bool); 4] = [
    ("function", "GET", Verb::Upload("kind=function", INVOKE), false),
    ("HTTP function", "GET", Verb::Upload("kind=function&http=true", HANDLE), false),
    ("action", "POST", Verb::NativeAction, false),
    ("keyed action", "POST", Verb::NativeAction, true),
];

/// A host that serves HTTP verbs, and the path of an object alice stored on it.
async fn world(leg: &str, runner: &str, limiter: Option<ReadLimiter>) -> (RFx, String) {
    let mut f = rfx(leg, runner, limiter, false);
    Arc::get_mut(&mut f.st).expect("a fresh state").http_verbs = Some(HttpVerbsConfig::for_test(&[], &[], false));
    crate::discovery::refresh_advertised_features(&f.st);
    let path = format!("rs{}/1", uniq());
    let (s, _, b) =
        raw_h(&f.st, "PUT", &format!("/act/{path}"), &f.tok, Some("application/json"), r#"{"k":"v"}"#).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    (f, path)
}

/// Deploy one of [`RUNS`] as a verb that reads `path` and answers a view; its route.
async fn deploy(f: &RFx, verb: Verb, path: &str) -> String {
    let route = format!("rv{}:view", uniq());
    let (flags, src) = match verb {
        Verb::Upload(flags, src) => (flags, src),
        Verb::NativeAction => {
            let policy = crate::policy::Policy::default_for("alice");
            let mut spec = NativeVerbSpec::new(VerbKind::Action, policy);
            spec.granted_data = true;
            spec.produces = Some(crate::discovery::PRESENTATION_MEDIA_TYPE.to_string());
            let path = path.to_string();
            let run: NativeHandler = Arc::new(move |ctx| Ok(ctx.get_at(&path, "k")?.unwrap_or_default().into_bytes()));
            f.exec.register_native_verb(&route, spec, run);
            return route;
        }
    };
    let (s, _, b) = raw_h(
        &f.st,
        "POST",
        &format!(
            "/act/modules?verb={route}&{flags}&exec=public&object=allow&lang=text/javascript&wall_ms=30000&produces={}",
            crate::discovery::PRESENTATION_MEDIA_TYPE.replace('+', "%2B")
        ),
        &f.tok,
        Some("text/javascript"),
        &src.replace("PATH", path),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    route
}

/// The status and `Restact-Read-Set` of one call as alice.
async fn call(f: &RFx, method: &str, route: &str, keyed: bool) -> (StatusCode, Option<String>, String) {
    call_until(f, method, route, keyed, None).await
}

/// [`call`] with the deadline the timeout layer would set.
async fn call_until(
    f: &RFx,
    method: &str,
    route: &str,
    keyed: bool,
    deadline: Option<std::time::Instant>,
) -> (StatusCode, Option<String>, String) {
    use tower::ServiceExt;
    let mut b = axum::http::Request::builder()
        .method(method)
        .uri(format!("/act/{route}"))
        .header("authorization", format!("Bearer {}", f.tok));
    if keyed {
        b = b.header("idempotency-key", format!("k{}", uniq()));
    }
    if let Some(d) = deadline {
        b = b.extension(crate::compile_cache::sched::RequestDeadline(d));
    }
    let resp = crate::build_router(f.st.clone(), Vec::new())
        .oneshot(b.body(axum::body::Body::empty()).unwrap())
        .await
        .unwrap();
    let (s, h) = (resp.status(), resp.headers().clone());
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let set = h.get("restact-read-set").map(|v| v.to_str().unwrap().to_string());
    (s, set, String::from_utf8_lossy(&body).to_string())
}

/// The runtime has one thread, this one, so a read on any other thread is on the blocking pool.
#[tokio::test]
async fn the_read_set_filter_reads_on_the_blocking_pool_under_the_runs_permit() {
    let Some(runner) = have_runner() else { return };
    let runtime = std::thread::current().id();
    for leg in LEGS {
        let (f, path) = world(leg, &runner, None).await;
        let all = f.st.wasm_limiter.available_permits();
        let seen: Arc<Mutex<Vec<(bool, usize)>>> = Default::default();
        let (seen2, limiter) = (seen.clone(), f.st.wasm_limiter.clone());
        f.gate.observe(move || {
            let on_runtime = std::thread::current().id() == runtime;
            seen2.lock().unwrap().push((on_runtime, limiter.available_permits()));
        });
        for (name, method, verb, keyed) in RUNS {
            let route = deploy(&f, verb, &path).await;
            f.gate.arm_attrs(&path, false);
            seen.lock().unwrap().clear();
            let (s, set, b) = call(&f, method, &route, keyed).await;
            assert_eq!(s, StatusCode::OK, "[{leg}] {name}: {b}");
            // The header names the path only after the filter has read it, so the reads below include the filter's.
            assert_eq!(set.as_deref(), Some(path.as_str()), "[{leg}] {name}: the read set");
            let seen = seen.lock().unwrap().clone();
            assert!(seen.len() >= 2, "[{leg}] {name}: the run's read and the filter's: {seen:?}");
            assert!(seen.iter().all(|(on_runtime, _)| !on_runtime), "[{leg}] {name}: a read on the runtime: {seen:?}");
            assert!(seen.iter().all(|(_, free)| *free < all), "[{leg}] {name}: a read without a permit: {seen:?}");
        }
    }
}

/// A call that ran is answered as such, with its header, while no blocking-read permit is free.
#[tokio::test]
async fn a_full_read_limiter_neither_refuses_a_finished_run_nor_drops_its_read_set() {
    let Some(runner) = have_runner() else { return };
    let limiter = ReadLimiter::new(Some(1), Some(1), Duration::from_millis(50));
    let (f, path) = world("mem", &runner, Some(limiter)).await;
    let mut routes = Vec::new();
    for (name, method, verb, keyed) in RUNS {
        routes.push((name, method, deploy(&f, verb, &path).await, keyed));
    }
    let alice = crate::auth::Principal { subject: Some("alice".into()), ..crate::auth::Principal::anonymous() };
    let _held = f.st.acquire_read(&alice, "test").await.unwrap_or_else(|_| panic!("the only read permit"));
    let (s, _, _) = raw_h(&f.st, "GET", "/act", &f.tok, None, "").await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "control: a listing finds the limiter full");
    for (name, method, route, keyed) in routes {
        let (s, set, b) = call(&f, method, &route, keyed).await;
        assert_eq!(s, StatusCode::OK, "{name}: {b}");
        assert_eq!(set.as_deref(), Some(path.as_str()), "{name}: the read set");
    }
}

/// A revalidated view is answered `304` without the filter's reads.
#[tokio::test]
async fn a_revalidated_view_costs_no_filter_reads() {
    use tower::ServiceExt;
    let Some(runner) = have_runner() else { return };
    let (f, path) = world("mem", &runner, None).await;
    let route = deploy(&f, Verb::Upload("kind=function", INVOKE), &path).await;
    let reads: Arc<Mutex<usize>> = Default::default();
    let reads2 = reads.clone();
    f.gate.observe(move || *reads2.lock().unwrap() += 1);
    f.gate.arm_attrs(&path, false);
    let get = |etag: Option<String>| {
        let mut b = axum::http::Request::builder()
            .uri(format!("/act/{route}"))
            .header("authorization", format!("Bearer {}", f.tok));
        if let Some(e) = etag {
            b = b.header("if-none-match", e);
        }
        crate::build_router(f.st.clone(), Vec::new()).oneshot(b.body(axum::body::Body::empty()).unwrap())
    };
    let first = get(None).await.unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    let etag = first.headers()["etag"].to_str().unwrap().to_string();
    let full = std::mem::take(&mut *reads.lock().unwrap());
    assert_eq!(get(Some(etag)).await.unwrap().status(), StatusCode::NOT_MODIFIED);
    let revalidated = *reads.lock().unwrap();
    assert_eq!(revalidated + 1, full, "the 304 makes the run's reads and not the filter's");
}

/// The filter gives up shortly before the request's deadline, and the finished run still answers. The router here has
/// no timeout layer, so only the filter looks at the deadline of this native action.
#[tokio::test]
async fn a_run_that_ends_close_to_its_deadline_answers_without_the_header() {
    let Some(runner) = have_runner() else { return };
    let (f, path) = world("mem", &runner, None).await;
    let route = deploy(&f, Verb::NativeAction, &path).await;
    let now = std::time::Instant::now();
    let (s, set, b) = call_until(&f, "POST", &route, false, Some(now + Duration::from_secs(600))).await;
    assert_eq!((s, set.as_deref()), (StatusCode::OK, Some(path.as_str())), "far from the deadline: {b}");
    let near = std::time::Instant::now() + Duration::from_millis(200);
    let (s, set, b) = call_until(&f, "POST", &route, false, Some(near)).await;
    assert_eq!((s, set), (StatusCode::OK, None), "inside the margin: {b}");
}
