//! The filter behind `Restact-Read-Set` reads the store once per recorded path (restact#2692). Those reads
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

const INVOKE: &str = r#"function invoke(i){ return JSON.stringify(obj.getAt("PATH", "k")); }"#;
const HANDLE: &str = r#"function handle(i){ return {body: JSON.stringify(obj.getAt("PATH", "k"))}; }"#;

/// Every way a run reaches a fresh response: (name, method, deploy flags, source, idempotency key).
const RUNS: [(&str, &str, &str, &str, bool); 6] = [
    ("function", "GET", "kind=function", INVOKE, false),
    ("action", "POST", "kind=action", INVOKE, false),
    ("keyed action", "POST", "kind=action", INVOKE, true),
    ("HTTP function", "GET", "kind=function&http=true", HANDLE, false),
    ("HTTP action", "POST", "kind=action&http=true", HANDLE, false),
    ("keyed HTTP action", "POST", "kind=action&http=true", HANDLE, true),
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
async fn deploy(f: &RFx, flags: &str, src: &str, path: &str) -> String {
    let route = format!("rv{}:view", uniq());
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
    use tower::ServiceExt;
    let mut b = axum::http::Request::builder()
        .method(method)
        .uri(format!("/act/{route}"))
        .header("authorization", format!("Bearer {}", f.tok));
    if keyed {
        b = b.header("idempotency-key", format!("k{}", uniq()));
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
        for (name, method, flags, src, keyed) in RUNS {
            let route = deploy(&f, flags, src, &path).await;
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
    for (name, method, flags, src, keyed) in RUNS {
        routes.push((name, method, deploy(&f, flags, src, &path).await, keyed));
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
