//! A JavaScript or Python source is parsed again on every call, out of the run fuel, so a source above a
//! per-tier size deployed without `fuel=` may answer `429` `cpu-budget` on every call. The deploy
//! says so in its `warnings` array: Python above 64 KiB (65536 bytes), JavaScript above 160 KiB (163840
//! bytes), at the default run fuel; an explicit `fuel=` or a smaller source gets nothing.
//!
//! The sources are valid and sized to the byte (a trailing comment pads them), so the boundary is exact.
//! Both executor backends: in-process over each store, and process isolation.

use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

use crate::store::Store;
use crate::tests::grants_tests::backends;
use crate::AppState;

pub(crate) const JS: &str = "text/javascript";
pub(crate) const PY: &str = "text/x-python";
/// Wall time only: the run fuel stays the default, which is the point.
const WALL: &str = "wall_ms=30000";
/// More than the source costs to parse; an explicit grant is the remedy the warning names.
const FUEL: &str = "fuel=3000000000";

fn runner(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join(rel)
}

/// The runner of `media`, or None (a skip, or a panic under `RESTACT_REQUIRE_JS` / `_PY`) when it is not built.
pub(crate) fn runner_for(media: &str) -> Option<PathBuf> {
    use crate::tests::require_artifact::{missing, Artifact};
    let (rel, what, kind) = if media == JS {
        ("examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm", "js_runner.wasm", Artifact::Js)
    } else {
        ("examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm", "py_runner.wasm", Artifact::Py)
    };
    let p = runner(rel);
    if p.exists() {
        return Some(p);
    }
    missing(kind, what);
    None
}

/// One tier under test.
#[derive(Clone, Copy)]
pub(crate) struct Tier {
    pub(crate) name: &'static str,
    pub(crate) media: &'static str,
    /// The largest source that deploys without the warning.
    pub(crate) limit: usize,
}
pub(crate) const PYTHON: Tier = Tier { name: "python", media: PY, limit: 65_536 };
pub(crate) const JAVASCRIPT: Tier = Tier { name: "javascript", media: JS, limit: 163_840 };
const TIERS: [Tier; 2] = [PYTHON, JAVASCRIPT];

impl Tier {
    /// A valid source of exactly `len` bytes whose `invoke` answers `w`.
    pub(crate) fn source(self, len: usize) -> String {
        let (head, mark) = if self.media == JS {
            ("function invoke(i){return 'w';}\n", "//")
        } else {
            ("def invoke(i): return 'w'\n", "#")
        };
        assert!(len >= head.len() + mark.len(), "length below the fixture's own size");
        format!("{head}{mark}{}", "x".repeat(len - head.len() - mark.len()))
    }
}

pub(crate) struct Resp {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Vec<u8>,
}

impl Resp {
    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).to_string()
    }
    /// The `warnings` array of a deploy answer.
    pub(crate) fn warnings(&self) -> Vec<String> {
        serde_json::from_slice::<Value>(&self.body)
            .ok()
            .and_then(|v| v["warnings"].as_array().cloned())
            .unwrap_or_default()
            .iter()
            .filter_map(|w| w.as_str().map(str::to_string))
            .collect()
    }
    /// Every member of every `Restact-Warning` header line.
    pub(crate) fn header_members(&self) -> Vec<String> {
        self.headers
            .get_all("restact-warning")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(',').map(|m| m.trim().to_string()).collect::<Vec<_>>())
            .collect()
    }
}

/// An executor (in-process or process-isolated) over a store, with the runner of one tier.
pub(crate) struct World {
    pub(crate) st: Arc<AppState>,
}

impl World {
    /// `auth` configures HS256; `dispatch` is `RESTACT_ACCESSOR_DISPATCH`.
    pub(crate) fn new(
        store: Arc<dyn Store>,
        process_dir: Option<&std::path::Path>,
        media: &str,
        auth: bool,
        dispatch: bool,
    ) -> Option<World> {
        let runner = runner_for(media)?;
        let inner = crate::wasm_exec::WasmtimeExecutor::new(store.clone()).expect("executor");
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
        let jwt = auth.then(|| crate::tests::grants_tests::SECRET.to_vec());
        let st = crate::tests::http_tests::mk_state(exec, jwt, Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = store;
        st.accessor_dispatch = dispatch;
        let st = Arc::new(st);
        if media == JS {
            crate::bootstrap::bootstrap_js_runner(&st, runner.to_str().unwrap());
        } else {
            crate::bootstrap::bootstrap_py_runner(&st, runner.to_str().unwrap());
        }
        Some(World { st })
    }

    /// Deploy `src` at `route` with `query` extra parameters and an optional bearer subject.
    pub(crate) async fn deploy(
        &self,
        route: &str,
        kind: &str,
        media: &str,
        src: &str,
        query: &str,
        sub: Option<&str>,
    ) -> Resp {
        let uri = format!("/act/modules?verb={route}&kind={kind}&lang={media}&{WALL}&{query}");
        self.send("POST", &uri, media, src.as_bytes().to_vec(), sub).await
    }

    /// One request with a body of `media`, answered whole.
    pub(crate) async fn send(&self, method: &str, uri: &str, media: &str, body: Vec<u8>, sub: Option<&str>) -> Resp {
        let mut rq = Request::builder().method(method).uri(uri).header(header::CONTENT_TYPE, media);
        if let Some(s) = sub {
            rq = rq.header(header::AUTHORIZATION, format!("Bearer {}", crate::tests::grants_tests::token(s)));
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
}

/// The warning entries about the run fuel.
fn fuel_warnings(r: &Resp) -> Vec<String> {
    r.warnings().into_iter().filter(|w| w.contains("fuel")).collect()
}

/// The deploy answered 201 with exactly one warning, about this size and this tier's default fuel.
fn assert_warns(r: &Resp, t: Tier, len: usize, ctx: &str) {
    assert_eq!(r.status, StatusCode::CREATED, "[{ctx}] {}", r.text());
    let w = r.warnings();
    assert_eq!(w.len(), 1, "[{ctx}] a {len}-byte {} source without fuel= must warn exactly once: {}", t.name, r.text());
    let w = &w[0];
    assert!(w.contains(&len.to_string()), "[{ctx}] the warning names the size {len}: {w}");
    assert!(w.to_lowercase().contains(t.name), "[{ctx}] the warning names the tier {}: {w}", t.name);
    assert!(w.contains("fuel="), "[{ctx}] the warning names the ?fuel= remedy: {w}");
    assert!(w.contains("may"), "[{ctx}] the warning says the run may fail: {w}");
    assert!(w.replace([',', '_'], "").contains("200000000"), "[{ctx}] the warning names the default fuel: {w}");
}

fn assert_quiet(r: &Resp, ctx: &str) {
    assert_eq!(r.status, StatusCode::CREATED, "[{ctx}] {}", r.text());
    assert!(fuel_warnings(r).is_empty(), "[{ctx}] no fuel warning expected: {}", r.text());
}

async fn in_process(f: impl AsyncFn(World, Tier, &str)) {
    for b in backends() {
        for t in TIERS {
            // A missing runner skips its own tier only.
            let Some(w) = World::new(b.store.clone(), None, t.media, false, true) else { continue };
            f(w, t, &format!("in-process/{}/{}", b.name, t.name)).await;
        }
    }
}

#[tokio::test]
async fn a_source_over_the_threshold_without_fuel_warns() {
    in_process(async |w, t, ctx| {
        let r = w.deploy("big", "function", t.media, &t.source(t.limit + 1), "", None).await;
        assert_warns(&r, t, t.limit + 1, ctx);
    })
    .await;
}

#[tokio::test]
async fn the_threshold_itself_is_quiet_and_one_byte_over_warns() {
    in_process(async |w, t, ctx| {
        let at = w.deploy("edgeAt", "function", t.media, &t.source(t.limit), "", None).await;
        assert_quiet(&at, &format!("{ctx} at {}", t.limit));
        let over = w.deploy("edgeOver", "function", t.media, &t.source(t.limit + 1), "", None).await;
        assert_warns(&over, t, t.limit + 1, ctx);
    })
    .await;
}

#[tokio::test]
async fn an_explicit_fuel_silences_the_warning() {
    in_process(async |w, t, ctx| {
        let r = w.deploy("granted", "function", t.media, &t.source(t.limit + 1), FUEL, None).await;
        assert_quiet(&r, ctx);
        assert!(r.warnings().is_empty(), "[{ctx}] nothing else to say: {}", r.text());
    })
    .await;
}

#[tokio::test]
async fn a_small_source_is_quiet() {
    in_process(async |w, t, ctx| {
        let r = w.deploy("small", "function", t.media, &t.source(200), "", None).await;
        assert_quiet(&r, ctx);
        assert!(r.warnings().is_empty(), "[{ctx}] {}", r.text());
    })
    .await;
}

#[tokio::test]
async fn replacing_a_verb_with_a_large_source_warns() {
    in_process(async |w, t, ctx| {
        let first = w.deploy("swap", "function", t.media, &t.source(200), "", None).await;
        assert_quiet(&first, ctx);
        let again = w.deploy("swap", "function", t.media, &t.source(t.limit + 1), "", None).await;
        assert_warns(&again, t, t.limit + 1, &format!("{ctx} replace"));
        let granted = w.deploy("swap", "function", t.media, &t.source(t.limit + 1), FUEL, None).await;
        assert_quiet(&granted, &format!("{ctx} replace with fuel="));
    })
    .await;
}

#[tokio::test]
async fn the_warning_is_the_same_under_process_isolation() {
    for t in TIERS {
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn Store> =
            Arc::new(crate::store::FsStore::open(crate::store::fs_store_root(dir.path())).expect("FsStore"));
        let Some(w) = World::new(store, Some(dir.path()), t.media, false, true) else { continue };
        let ctx = format!("process/fs/{}", t.name);
        let over = w.deploy("isoOver", "function", t.media, &t.source(t.limit + 1), "", None).await;
        assert_warns(&over, t, t.limit + 1, &ctx);
        let at = w.deploy("isoAt", "function", t.media, &t.source(t.limit), "", None).await;
        assert_quiet(&at, &ctx);
        let granted = w.deploy("isoFuel", "function", t.media, &t.source(t.limit + 1), FUEL, None).await;
        assert_quiet(&granted, &ctx);
    }
}

/// A valid verb component padded with a trailing custom section to `total` bytes.
fn padded_component(total: usize) -> Vec<u8> {
    let base = crate::tests::link_at_deploy_tests::verb_component("");
    // id 0, a 4-byte (non-minimal) size, a one-byte name, then the padding.
    let size = total - base.len() - 5;
    let mut out = base;
    out.push(0);
    out.extend([
        0x80 | (size & 0x7f) as u8,
        0x80 | ((size >> 7) & 0x7f) as u8,
        0x80 | ((size >> 14) & 0x7f) as u8,
        ((size >> 21) & 0x7f) as u8,
    ]);
    out.extend([1, b'x']);
    out.resize(total, 0);
    out
}

#[tokio::test]
async fn a_large_wasm_deploy_is_quiet() {
    in_process(async |w, _t, ctx| {
        let wasm = padded_component(PYTHON.limit.max(JAVASCRIPT.limit) + 40_000);
        let uri = format!("/act/modules?verb=bigwasm&kind=function&{WALL}");
        let r = w.send("POST", &uri, "application/wasm", wasm, None).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{ctx}] {}", r.text());
        assert!(r.warnings().is_empty(), "[{ctx}] a wasm deploy carries no source-size warning: {}", r.text());
    })
    .await;
}

#[tokio::test]
async fn the_smallest_explicit_fuel_counts_as_explicit_and_is_quiet() {
    in_process(async |w, t, ctx| {
        let r = w.deploy("least", "function", t.media, &t.source(t.limit + 1), "fuel=1", None).await;
        assert_quiet(&r, ctx);
        assert!(r.warnings().is_empty(), "[{ctx}] fuel=1 names its own fuel: {}", r.text());
    })
    .await;
}

#[tokio::test]
async fn replacing_the_code_in_place_with_a_large_source_carries_no_warning() {
    in_process(async |w, t, ctx| {
        let first = w.deploy("vs:swap", "function", t.media, &t.source(200), "", None).await;
        assert_quiet(&first, ctx);
        let put = w.send("PUT", "/act/vs:swap/code", t.media, t.source(t.limit + 1).into_bytes(), None).await;
        assert_eq!(put.status, StatusCode::NO_CONTENT, "[{ctx}] {}", put.text());
        assert!(put.body.is_empty(), "[{ctx}] a 204 has no body: {}", put.text());
        assert!(put.header_members().is_empty(), "[{ctx}] no Restact-Warning member: {:?}", put.headers);
    })
    .await;
}

#[tokio::test]
async fn replacing_an_accessor_verbs_code_or_policy_carries_no_name_warning() {
    in_process(async |w, t, ctx| {
        let first = w.deploy("largesrc/{id}:get", "function", t.media, &t.source(200), "exec=public", None).await;
        assert_eq!(first.status, StatusCode::CREATED, "[{ctx}] {}", first.text());
        let uri = "/act/largesrc/%7Bid%7D:get/code";
        let put = w.send("PUT", uri, t.media, t.source(t.limit + 1).into_bytes(), None).await;
        assert_eq!(put.status, StatusCode::NO_CONTENT, "[{ctx}] {}", put.text());
        assert!(put.header_members().is_empty(), "[{ctx}] PUT code: no member: {:?}", put.headers);
        let pol = w
            .send(
                "PUT",
                "/act/largesrc/%7Bid%7D:get/policy",
                "application/json",
                br#"{"execute":"public"}"#.to_vec(),
                None,
            )
            .await;
        assert!(pol.status.is_success(), "[{ctx}] {}", pol.text());
        assert!(
            pol.header_members().iter().all(|m| !m.starts_with("accessor-name")),
            "[{ctx}] PUT policy: no accessor-name member: {:?}",
            pol.headers
        );
    })
    .await;
}
