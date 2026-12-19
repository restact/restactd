//! restact#491 (ADR-0123): a source-validation TIMEOUT is `503 unavailable` + `Retry-After` and
//! changes nothing, on every path that validates a source (deploy, `PUT :code`, `PUT :policy`,
//! `POST :rollback`), for both script tiers and both executor backends.
//!
//! **Why these are host tests, not shell assertions.** The window is wall-clock, so a black-box
//! suite can only race a real parse against it, and the outcome moves with the CPU. Here the
//! executor under test gets a 1 ms window, so the deadline fires at the first 10 ms epoch tick
//! (the smallest the engine can express), while a ~250 KiB source costs 100 to 300 ms of CPU to
//! parse on pathfinder. On a CPU twice as fast the estimate is Python 60 to 75 ms (6 to 7.5
//! ticks) and JS 35 to 45 ms (3.5 to 4.5 ticks): a thin margin on JS, widened by any slower machine.
//! The window is set on the one executor each test builds; nothing process-global changes.
//!
//! **Two phases.** The prior versions are deployed through an executor at the default window,
//! then a SECOND executor is built over the same store with the 1 ms window (it rehydrates
//! the registry from the store), so "the stored verb still serves the prior version" is a
//! statement about what the store and the new executor hold, not about a cached value.
//!
//! **Must-fail check.** Raising `SHORT_WINDOW_MS` to a generous value makes every `503`
//! assertion here fail (the sources then validate), which is the proof the budget is what
//! produces the refusal.

use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::store::Store;
use crate::tests::grants_tests::{backends, uniq};
use crate::AppState;

/// The window the executor under test validates within (the engine's floor is one 10 ms tick).
const SHORT_WINDOW_MS: u64 = 1;

const JS: &str = "text/javascript";
const PY: &str = "text/x-python";
/// The upload asks for headroom: a run re-parses the source (see the deploy query in the shell suite).
const BUDGET: &str = "wall_ms=30000&fuel=3000000000";

fn runner(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join(rel)
}
fn js_runner() -> PathBuf {
    runner("examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm")
}
fn py_runner() -> PathBuf {
    runner("examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm")
}

/// True when both runners exist; panics under `RESTACT_REQUIRE_JS=1` / `RESTACT_REQUIRE_PY=1`.
fn have_runners() -> bool {
    let mut ok = true;
    if !js_runner().exists() {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Js, "js_runner.wasm");
        ok = false;
    }
    if !py_runner().exists() {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Py, "py_runner.wasm");
        ok = false;
    }
    ok
}

/// The two tiers under test.
#[derive(Clone, Copy)]
struct Tier {
    name: &'static str,
    media: &'static str,
}
const TIERS: [Tier; 2] = [Tier { name: "js", media: JS }, Tier { name: "py", media: PY }];

impl Tier {
    /// A tiny valid source whose `invoke` answers `tag`.
    fn small(self, tag: &str) -> String {
        match self.media {
            JS => format!("function invoke(i){{return '{tag}';}}\n"),
            _ => format!("def invoke(i): return '{tag}'\n"),
        }
    }

    /// A valid source of about 250 KiB (under the 256 KiB cap) whose `invoke` answers `tag`.
    fn big(self, tag: &str) -> String {
        let mut s = self.small(tag);
        let mut n = 0;
        while s.len() < 250_000 {
            match self.media {
                JS => s.push_str(&format!(
                    "function f{n}(a,b){{var c=a+b*{n};if(c>{n}){{return c-{n};}}return [a,b,c].map(function(x){{return x*2;}});}}\n"
                )),
                _ => s.push_str(&format!(
                    "def f{n}(a, b):\n    c = a + b * {n}\n    if c > {n}:\n        return c - {n}\n    return [a, b, c]\n"
                )),
            }
            n += 1;
        }
        assert!(s.len() <= 262_144, "fixture exceeds the source cap");
        s
    }
}

/// One response, read once: status, headers and body come from the same request.
struct Resp {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}
impl Resp {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).to_string()
    }
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

/// A world: an executor (in-process or process-isolated) over `store`, open (no auth).
struct World {
    st: Arc<AppState>,
}

impl World {
    /// `window` None = the default; `process` wraps the executor in a `ProcessExecutor`
    /// (`data_dir` is the store's directory, needed only for that wrapper).
    fn new(store: Arc<dyn Store>, window: Option<u64>, process_dir: Option<&std::path::Path>, t: Tier) -> World {
        let mut inner = crate::wasm_exec::WasmtimeExecutor::new(store.clone()).expect("executor");
        if let Some(ms) = window {
            inner.set_source_validate_wall_ms(ms);
        }
        let exec: Arc<dyn crate::executors::Executor> = match process_dir {
            Some(d) => {
                let mut pe =
                    crate::process_exec::ProcessExecutor::new(inner, Some(d.to_str().expect("utf8").to_string()))
                        .expect("process executor");
                pe.set_confinement(None);
                Arc::new(pe)
            }
            None => Arc::new(inner),
        };
        let st = crate::tests::http_tests::mk_state(exec, None, Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = store;
        let st = Arc::new(st);
        // Only the tested tier's runner is compiled.
        if t.media == JS {
            crate::bootstrap::bootstrap_js_runner(&st, js_runner().to_str().unwrap());
        } else {
            crate::bootstrap::bootstrap_py_runner(&st, py_runner().to_str().unwrap());
        }
        World { st }
    }

    async fn call(&self, method: &str, uri: &str, ct: Option<&str>, body: Vec<u8>) -> Resp {
        let mut rq = Request::builder().method(method).uri(uri);
        if let Some(ct) = ct {
            rq = rq.header(header::CONTENT_TYPE, ct);
        }
        let resp = crate::build_router(self.st.clone(), Vec::new())
            .oneshot(rq.body(Body::from(body)).unwrap())
            .await
            .expect("response");
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap().to_vec();
        Resp { status, headers, body }
    }

    async fn get(&self, uri: &str) -> Resp {
        self.call("GET", uri, None, Vec::new()).await
    }

    /// Deploy `src` at `route`; returns the whole response.
    async fn deploy(&self, route: &str, t: Tier, src: &str) -> Resp {
        let uri = format!("/act/modules?verb={route}&kind=function&lang={}&{BUDGET}", t.media);
        self.call("POST", &uri, Some(t.media), src.as_bytes().to_vec()).await
    }

    async fn must_deploy(&self, route: &str, t: Tier, src: &str) {
        let r = self.deploy(route, t, src).await;
        assert_eq!(r.status, StatusCode::CREATED, "setup deploy {route} ({}): {}", t.name, r.text());
    }

    /// The route's stored state, as a comparable snapshot: policy, history (shas and all),
    /// the stored source bytes, and what the verb answers.
    async fn snapshot(&self, route: &str, invoke: bool) -> Value {
        let policy = self.get(&format!("/act/{route}/policy")).await;
        let history = self.get(&format!("/act/{route}/history")).await;
        let code = self.get(&format!("/act/{route}/code")).await;
        let mut v = json!({
            "policy": [policy.status.as_u16(), policy.text()],
            "history": [history.status.as_u16(), history.text()],
            "code": [code.status.as_u16(), crate::store::sha256_hex(&code.body)],
        });
        if invoke {
            let r = self.get(&format!("/act/{route}?input=x")).await;
            v["serves"] = json!([r.status.as_u16(), r.text()]);
        }
        v
    }
}

/// The one-response contract for a timeout: 503, `Retry-After`, problem type `unavailable`
/// in a non-empty body.
fn assert_timeout(r: &Resp, what: &str) {
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{what}: want 503, got {} {}", r.status, r.text());
    assert!(r.headers.get(header::RETRY_AFTER).is_some(), "{what}: 503 without Retry-After");
    assert!(!r.body.is_empty(), "{what}: empty 503 body");
    // Pin the budget path's own detail: an in-flight-permit 503 is also `unavailable`.
    assert!(
        r.text().contains("source validation timed out"),
        "{what}: a 503, but not the validation timeout: {}",
        r.text()
    );
    let j = r.json();
    let ty = j.get("restact_code").or_else(|| j.get("type")).map(|v| v.to_string()).unwrap_or_default();
    assert!(ty.contains("unavailable"), "{what}: problem type must be unavailable: {}", r.text());
}

/// Every path, one tier, one backend. `invoke` says whether the verbs can be run (needs no worker
/// binary, so only the in-process backend does).
async fn run_paths(store: Arc<dyn Store>, process_dir: Option<&std::path::Path>, t: Tier, label: &str) {
    let u = uniq("sv");
    let (route_pol, route_code, route_rb, route_rd, route_new) =
        (format!("{u}:pol"), format!("{u}:code"), format!("{u}:rb"), format!("{u}:rd"), format!("{u}:new"));
    let invoke = process_dir.is_none();

    // Phase 1: the prior versions, deployed at the default window. A 201 for each big source is
    // the control: the same source the short window refuses below is valid.
    let p1 = World::new(store.clone(), None, process_dir, t);
    p1.must_deploy(&route_pol, t, &t.big("pol")).await;
    p1.must_deploy(&route_code, t, &t.small("v1")).await;
    p1.must_deploy(&route_rb, t, &t.big("big")).await;
    p1.must_deploy(&route_rb, t, &t.small("v2")).await;
    p1.must_deploy(&route_rd, t, &t.small("rd1")).await;
    let hist = p1.get(&format!("/act/{route_rb}/history")).await.json();
    let runner_sha = hist["sha256"].as_str().expect("history sha256").to_string();
    drop(p1);

    // Phase 2: the same store, a 1 ms validation window.
    let w = World::new(store, Some(SHORT_WINDOW_MS), process_dir, t);
    let big = t.big("again");
    let ctx = |p: &str| format!("[{label}/{}] {p}", t.name);

    // deploy of a new verb: nothing is stored.
    let r = w.deploy(&route_new, t, &big).await;
    assert_timeout(&r, &ctx("deploy of a new verb"));
    assert_eq!(
        w.get(&format!("/act/{route_new}/code")).await.status,
        StatusCode::NOT_FOUND,
        "{}",
        ctx("timed-out deploy stored code")
    );
    if invoke {
        assert_eq!(
            w.get(&format!("/act/{route_new}?input=x")).await.status,
            StatusCode::NOT_FOUND,
            "{}",
            ctx("timed-out deploy registered a verb")
        );
    }

    // deploy over an existing verb: the prior version stays.
    let before = w.snapshot(&route_rd, invoke).await;
    let r = w.deploy(&route_rd, t, &big).await;
    assert_timeout(&r, &ctx("redeploy over an existing verb"));
    assert_eq!(w.snapshot(&route_rd, invoke).await, before, "{}", ctx("redeploy changed the stored verb"));
    if invoke {
        assert_eq!(
            w.get(&format!("/act/{route_rd}?input=x")).await.text(),
            "rd1",
            "{}",
            ctx("rd serves its prior version")
        );
    }

    // PUT :code
    let before = w.snapshot(&route_code, invoke).await;
    let r = w.call("PUT", &format!("/act/{route_code}/code"), Some(t.media), big.clone().into_bytes()).await;
    assert_timeout(&r, &ctx("PUT :code"));
    assert_eq!(w.snapshot(&route_code, invoke).await, before, "{}", ctx("PUT :code changed the stored verb"));
    if invoke {
        assert_eq!(
            w.get(&format!("/act/{route_code}?input=x")).await.text(),
            "v1",
            "{}",
            ctx("code verb serves its prior version")
        );
    }

    // PUT :policy of a source verb (re-validates the stored source).
    let before = w.snapshot(&route_pol, false).await;
    let r = w
        .call("PUT", &format!("/act/{route_pol}/policy"), Some("application/json"), br#"{"execute":"public"}"#.to_vec())
        .await;
    assert_timeout(&r, &ctx("PUT :policy"));
    assert_eq!(w.snapshot(&route_pol, false).await, before, "{}", ctx("PUT :policy changed the policy or the verb"));

    // POST :rollback to the big source.
    let before = w.snapshot(&route_rb, invoke).await;
    let body = json!({
        "sha256": runner_sha,
        "sourceSha256": crate::store::sha256_hex(t.big("big").as_bytes()),
        "sourceMediaType": t.media,
    });
    let r = w
        .call("POST", &format!("/act/{route_rb}/rollback"), Some("application/json"), body.to_string().into_bytes())
        .await;
    assert_timeout(&r, &ctx("POST :rollback"));
    assert_eq!(w.snapshot(&route_rb, invoke).await, before, "{}", ctx("rollback changed the stored verb"));
    if invoke {
        assert_eq!(w.get(&format!("/act/{route_rb}?input=x")).await.text(), "v2", "{}", ctx("rb serves v2"));
    }

    // Not a verdict on the source: a genuine syntax error is still 422 under the same window.
    // (A parse error surfaces at the first token, well inside one tick; if the host is so loaded
    // that even this elapses, the 503 is accepted, never a 500.)
    let bad = if t.media == JS { "function invoke(x){ return " } else { "def invoke(i:" };
    let r = w.deploy(&format!("{u}:bad"), t, bad).await;
    assert!(
        r.status == StatusCode::UNPROCESSABLE_ENTITY || r.status == StatusCode::SERVICE_UNAVAILABLE,
        "{}: {} {}",
        ctx("syntax error under the short window"),
        r.status,
        r.text()
    );
}

#[tokio::test]
async fn source_validation_timeout_is_503_and_changes_nothing_in_process() {
    if !have_runners() {
        return;
    }
    for b in backends() {
        for t in TIERS {
            run_paths(b.store.clone(), None, t, &format!("in-process/{}", b.name)).await;
        }
    }
}

#[tokio::test]
async fn source_validation_timeout_is_503_and_changes_nothing_under_process_isolation() {
    if !have_runners() {
        return;
    }
    for t in TIERS {
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn Store> =
            Arc::new(crate::store::FsStore::open(crate::store::fs_store_root(dir.path())).expect("FsStore"));
        run_paths(store, Some(dir.path()), t, "process/fs").await;
    }
}

/// The built-in examples are trusted operator files, so the upload window does not gate their seed
/// (a slow node otherwise left `hello-py:greet` undeployed), while an upload still meets the window.
#[tokio::test]
async fn built_in_examples_seed_under_a_tight_window_but_uploads_still_time_out() {
    if !have_runners() {
        return;
    }
    let examples = runner("examples").canonicalize().expect("examples exists");
    for (t, route) in [(TIERS[0], "hello:greet"), (TIERS[1], "hello-py:greet")] {
        let w = World::new(Arc::new(crate::store::MemStore::new()), Some(SHORT_WINDOW_MS), None, t);
        let plan =
            crate::seed::plan(&crate::write_rules::WriteRules::from_state(&w.st), std::slice::from_ref(&examples))
                .expect("the bundle plans");
        crate::seed::apply(&w.st, &plan).expect("the bundle applies");
        let r = w.get(&format!("/act/{route}?input=Ada")).await;
        assert_eq!(
            r.status,
            StatusCode::OK,
            "{}: the seeded example {route} must answer under a {SHORT_WINDOW_MS} ms validation window: {}",
            t.name,
            r.text()
        );
        // The window keeps guarding uploads: the same executor still refuses a big source.
        let up = w.deploy(&format!("seedguard:{}", t.name), t, &t.big("x")).await;
        assert_timeout(&up, &format!("{} upload under the same window", t.name));
    }
}

/// A deploy of the ~250 KiB source under the 1 ms window, straight on the executor: the trusted
/// seed path deploys it (no timing race, unlike the ~400-byte examples), the upload path still
/// answers the validation timeout. `process_dir` wraps the executor in a `ProcessExecutor`, whose
/// forward must reach the trusted path or the windowed default brings the seed flake back.
async fn trusted_seed_beats_the_window(
    store: Arc<dyn Store>,
    process_dir: Option<&std::path::Path>,
    t: Tier,
    label: &str,
) {
    let w = World::new(store, Some(SHORT_WINDOW_MS), process_dir, t);
    let opts = || crate::wasm_exec::DeployOptions {
        kind: crate::wasm_exec::VerbKind::Function,
        limits: crate::wasm_exec::Limits { wall_clock_ms: 30_000, ..Default::default() },
        source_media_type: t.media.to_string(),
        ..crate::tests::wasi_wall_tests::wait_opts()
    };
    let src = t.big("trusted").into_bytes();
    let ext = if t.media == JS { "js" } else { "py" };
    let bundle = tempfile::tempdir().expect("tempdir");
    std::fs::write(bundle.path().join(format!("big.{ext}")), &src).expect("write the script");
    let manifest = json!({"restact_seed": 1, "entries": [
        {"verb": format!("trusted-seed-{}:big", t.name), "kind": "function", "module": format!("big.{ext}"), "wall_ms": 30_000}
    ]});
    std::fs::write(bundle.path().join("restact-seed.json"), manifest.to_string()).expect("write the manifest");
    let exec = w.st.exec.clone();
    let upload_route = format!("trusted-upload:{}", t.name);
    // Straight on the trait method: the trusted preparation beats the window, the ordinary one still meets it, and
    // preparing registers nothing.
    let direct = format!("trusted-direct-{}:big", t.name);
    let (e3, o3, s3, r3) = (exec.clone(), opts(), src.clone(), direct.clone());
    let (trusted, windowed) = tokio::task::spawn_blocking(move || {
        (e3.prepare_source_trusted(&r3, &s3, &o3).map(|_| ()), e3.prepare_deploy(&r3, &s3, false, &o3).map(|_| ()))
    })
    .await
    .expect("join");
    assert!(
        trusted.is_ok(),
        "{label}/{}: prepare_source_trusted must pass under a {SHORT_WINDOW_MS} ms window: {:?}",
        t.name,
        trusted.err().map(|e| e.to_string())
    );
    assert!(
        matches!(windowed, Err(crate::wasm_exec::DeployError::ValidationTimeout)),
        "{label}/{}: prepare_deploy must still meet the window, got {:?}",
        t.name,
        windowed.err().map(|e| e.to_string())
    );
    assert!(exec.verb_registration_at(&direct).is_none(), "{label}/{}: preparing registers nothing", t.name);
    // The seed prepares through the executor's trusted path (ADR-0123 as amended by ADR-0193), so the upload window does not bound it.
    let plan = crate::seed::plan(&crate::write_rules::WriteRules::from_state(&w.st), &[bundle.path().to_path_buf()])
        .expect("the bundle plans");
    let seeded = tokio::task::spawn_blocking({
        let st = w.st.clone();
        move || crate::seed::apply(&st, &plan)
    })
    .await
    .expect("join");
    assert!(
        seeded.is_ok(),
        "{label}/{}: the seed must deploy under a {SHORT_WINDOW_MS} ms window: {:?}",
        t.name,
        seeded.err().map(|e| e.to_string())
    );
    assert!(
        w.st.exec.verb_registration_at(&format!("trusted-seed-{}:big", t.name)).is_some(),
        "{label}/{}: the seeded verb is registered",
        t.name
    );
    let (e2, o2) = (exec, opts());
    let upload = tokio::task::spawn_blocking(move || e2.deploy_source(&upload_route, &src, o2)).await.expect("join");
    assert!(
        matches!(upload, Err(crate::wasm_exec::DeployError::ValidationTimeout)),
        "{label}/{}: the upload path must still hit the window, got {:?}",
        t.name,
        upload.map(|_| ()).err().map(|e| e.to_string())
    );
}

#[tokio::test]
async fn trusted_seed_path_ignores_the_upload_window_in_process() {
    if !have_runners() {
        return;
    }
    for t in TIERS {
        trusted_seed_beats_the_window(Arc::new(crate::store::MemStore::new()), None, t, "in-process").await;
    }
}

#[tokio::test]
async fn trusted_seed_path_ignores_the_upload_window_under_process_isolation() {
    if !have_runners() {
        return;
    }
    for t in TIERS {
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn Store> =
            Arc::new(crate::store::FsStore::open(crate::store::fs_store_root(dir.path())).expect("FsStore"));
        trusted_seed_beats_the_window(store, Some(dir.path()), t, "process/fs").await;
    }
}
