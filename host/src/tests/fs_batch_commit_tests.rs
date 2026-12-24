//! restactd#1793 through the executor: an atomic commit the filesystem store refuses part-way answers
//! 503 `unavailable` and leaves every object the invocation wrote as it was: body, ETag, provenance,
//! change events and lifecycle hooks.
//!
//! A verb writes its bound object and two foreign objects, one sorting before it and one after. The
//! store fails the bound object's state write (`set_fail_state_write_for`), so the commit has landed
//! the earlier key when it stops. Each cell first runs the same verb unfaulted: the writes land, the
//! hook runs and an event is published, so a renamed topic or a hook that never fires breaks the cell
//! instead of turning the "nothing moved" checks vacuous.
//!
//! Process isolation is in the black-box suite (the worker binary), not here.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::http_verb::HttpVerbsConfig;
use crate::store::{FsStore, Store};
use crate::tests::grants_tests::{token, uniq};
use crate::wasm_exec::WasmtimeExecutor;

const RUNNER_REL: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";

fn runner() -> Option<String> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(RUNNER_REL);
    if p.exists() {
        return Some(p.to_string_lossy().into_owned());
    }
    assert!(
        std::env::var("RESTACT_REQUIRE_JS").as_deref() != Ok("1"),
        "RESTACT_REQUIRE_JS=1 but the runner is unavailable at {}",
        p.display()
    );
    eprintln!("  (skip) runner unavailable: {}", p.display());
    None
}

struct Out {
    status: StatusCode,
    etag: Option<String>,
    text: String,
}

async fn send(st: &Arc<AppState>, method: &str, uri: &str, tok: &str, body: &str) -> Out {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {tok}"))
        .body(Body::from(body.to_string()))
        .expect("request");
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.expect("response");
    let status = resp.status();
    let etag = resp.headers().get(header::ETAG).map(|v| v.to_str().unwrap().to_string());
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    Out { status, etag, text: String::from_utf8_lossy(&bytes).into_owned() }
}

/// What an observer can see of one object.
#[derive(Debug, PartialEq)]
struct Seen {
    body: String,
    etag: Option<String>,
    provenance: Value,
    events: usize,
    hook_runs: u64,
}

struct Fx {
    st: Arc<AppState>,
    exec: Arc<WasmtimeExecutor>,
    fs: Arc<FsStore>,
    _dir: tempfile::TempDir,
    alice: String,
    root: String,
}

impl Fx {
    async fn new(js: &str, atomic: bool) -> Fx {
        let dir = tempfile::tempdir().unwrap();
        let fs = Arc::new(FsStore::open(dir.path()).unwrap());
        let store: Arc<dyn Store> = fs.clone();
        let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        exec.set_atomic_invocation(atomic);
        let exec = Arc::new(exec);
        let st = crate::tests::http_tests::mk_state(
            exec.clone(),
            Some(crate::tests::grants_tests::SECRET.to_vec()),
            Default::default(),
        );
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = store;
        crate::bootstrap::bootstrap_js_runner(&st, js);
        st.http_verbs = Some(HttpVerbsConfig::for_test(&["x-a", "x-b"], &[], false));
        let st = Arc::new(st);
        crate::discovery::refresh_advertised_features(&st);
        let root: String = uniq("fb").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase();
        Fx { st, exec, fs, _dir: dir, alice: token("alice"), root }
    }

    fn a1(&self) -> String {
        format!("{}/a1", self.root)
    }
    fn bnd(&self) -> String {
        format!("{}/bnd", self.root)
    }
    fn z1(&self) -> String {
        format!("{}/z1", self.root)
    }
    fn hits(&self) -> String {
        format!("{}h/hits", self.root)
    }

    async fn put(&self, path: &str, body: &str) {
        let o = send(&self.st, "PUT", &format!("/act/{path}"), &self.alice, body).await;
        assert!(o.status.is_success(), "PUT {path}: {} {}", o.status, o.text);
    }

    async fn deploy(&self, route: &str, query: &str, src: &str) {
        let q = format!("verb={route}&kind=action&exec=public&object=allow&lang=text/javascript&wall_ms=30000{query}");
        let o = send(&self.st, "POST", &format!("/act/modules?{q}"), &self.alice, src).await;
        assert_eq!(o.status, StatusCode::CREATED, "deploy {route}: {}", o.text);
    }

    /// The objects at `v0`, an onChange hook that counts its runs, and the verb `go`: it writes the
    /// bound object and both foreign ones. `http` deploys it as an HTTP verb answering 201.
    async fn setup(&self, http: bool) {
        self.put(&self.hits(), "{}").await;
        for p in [self.a1(), self.bnd(), self.z1()] {
            self.put(&p, r#"{"k":"v0"}"#).await;
        }
        let h = self.hits();
        let hook = format!(
            r#"function invoke(i){{ var e={{}}; try{{e=JSON.parse(i);}}catch(x){{}} var k="h_"+String(e.object||"direct").replace(/[^A-Za-z0-9]/g,"_"); var n=Number(obj.getAt("{h}",k)||"0")+1; obj.setAt("{h}",k,String(n)); return "ran"; }}"#
        );
        self.deploy(&format!("{}/{{id}}:onChange", self.root), "", &hook).await;
        let writes = format!(
            r#"obj.setAt("{a}","k","new"); obj.set("k","new"); obj.setAt("{z}","k","new");"#,
            a = self.a1(),
            z = self.z1()
        );
        let (src, query) = if http {
            (format!(r#"function handle(i){{ {writes} return {{status: 201, body: "made"}}; }}"#), "&http=true")
        } else {
            (format!(r#"function invoke(i){{ {writes} return "ok"; }}"#), "")
        };
        self.deploy(&format!("{}/{{id}}:go", self.root), query, &src).await;
    }

    async fn seen(&self, path: &str) -> Seen {
        let o = send(&self.st, "GET", &format!("/act/{path}"), &self.alice, "").await;
        assert_eq!(o.status, StatusCode::OK, "GET {path}: {}", o.text);
        let p = send(&self.st, "GET", &format!("/act/{path}?meta=provenance"), &self.alice, "").await;
        assert_eq!(p.status, StatusCode::OK, "provenance {path}: {}", p.text);
        let (replay, _rx) = self.exec.event_bus().subscribe(path, 0);
        let events = replay
            .iter()
            .filter_map(|e| serde_json::from_str::<Value>(&e.data).ok())
            .filter(|p| matches!(p["event"].as_str(), Some("onChange" | "onCreate")))
            .count();
        let h = self.st.store.get_attrs(&self.hits()).unwrap_or_default();
        let key = format!("h_{}", path.replace(|c: char| !c.is_ascii_alphanumeric(), "_"));
        let hook_runs = h.get(&key).and_then(|v| v.as_str()).and_then(|n| n.parse().ok()).unwrap_or(0);
        Seen {
            body: o.text,
            etag: o.etag,
            provenance: serde_json::from_str(&p.text).expect("provenance json"),
            events,
            hook_runs,
        }
    }

    async fn all(&self) -> Vec<Seen> {
        vec![self.seen(&self.a1()).await, self.seen(&self.bnd()).await, self.seen(&self.z1()).await]
    }

    async fn go(&self) -> Out {
        send(&self.st, "POST", &format!("/act/{}:go", self.bnd()), &self.alice, "{}").await
    }

    /// Put the three objects back to `v0` and let the hooks settle, so the next observation is a delta of one call.
    async fn reset(&self) {
        for p in [self.a1(), self.bnd(), self.z1()] {
            self.put(&p, r#"{"k":"v0"}"#).await;
        }
    }
}

/// Run the verb unfaulted (the control), reset, then run it with the bound object's write failing.
async fn cell(http: bool, atomic: bool) {
    let Some(js) = runner() else { return };
    let case = format!("http={http} atomic={atomic}");
    let fx = Fx::new(&js, atomic).await;
    fx.setup(http).await;
    // Control: the unfaulted verb writes all three objects, publishes their events and fires the hook.
    let before = fx.all().await;
    let ok = fx.go().await;
    assert!(ok.status.is_success(), "{case}: control: {} {}", ok.status, ok.text);
    if http {
        assert_eq!(ok.status, StatusCode::CREATED, "{case}: control: the HTTP verb answers its own 201: {}", ok.text);
    }
    let landed = fx.all().await;
    for ((b, a), name) in before.iter().zip(&landed).zip(["a1", "bnd", "z1"]) {
        assert!(a.body.contains("\"new\"") && a.body != b.body, "{case}: control: {name} was written: {}", a.body);
        assert!(
            a.hook_runs > b.hook_runs,
            "{case}: control: the onChange hook fired for {name} ({} -> {}): the hook read is not seeing runs",
            b.hook_runs,
            a.hook_runs
        );
        assert!(a.events > b.events, "{case}: control: an event was published for {name}");
    }
    fx.reset().await;
    let before = fx.all().await;
    fx.fs.set_fail_state_write_for(Some(fx.bnd()));
    let r = fx.go().await;
    fx.fs.set_fail_state_write_for(None);
    let after = fx.all().await;
    assert_eq!(
        r.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{case}: a commit the store refuses answers 503, observed {}: {}",
        r.status,
        r.text
    );
    assert!(r.text.contains("unavailable"), "{case}: the problem code is `unavailable`: {}", r.text);
    for ((b, a), name) in before.iter().zip(&after).zip(["a1", "bnd", "z1"]) {
        assert_eq!(a.body, b.body, "{case}: {name}: the body is unchanged");
        assert_eq!(a.etag, b.etag, "{case}: {name}: the ETag is unchanged");
        assert_eq!(a.provenance, b.provenance, "{case}: {name}: no provenance stamp");
        assert_eq!(a.events, b.events, "{case}: {name}: no change event");
        assert_eq!(a.hook_runs, b.hook_runs, "{case}: {name}: no lifecycle hook");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fsb_a_js_verb_at_atomic_invocation_leaves_all_three_objects_unchanged_on_a_refused_commit() {
    cell(false, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fsb_an_http_verb_answering_201_at_conditional_leaves_all_three_objects_unchanged_on_a_refused_commit() {
    cell(true, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fsb_an_http_verb_at_atomic_invocation_leaves_all_three_objects_unchanged_on_a_refused_commit() {
    cell(true, true).await;
}

/// A native verb's two buffered `set_at` calls commit as one batch: the second key's write fails and the first
/// does not stay.
#[test]
fn fsb_a_native_verb_with_two_set_at_calls_leaves_both_targets_unchanged_on_a_refused_commit() {
    use crate::wasm_exec::{InvokeError, NativeCtx, NativeHandler, NativeVerbSpec, VerbKind};
    let dir = tempfile::tempdir().unwrap();
    let fs = Arc::new(FsStore::open(dir.path()).unwrap());
    let store: Arc<dyn Store> = fs.clone();
    for p in ["natfb/a", "natfb/z"] {
        store.put_attrs(p, &crate::store::Attrs::from([("k".to_string(), "v0".into())])).unwrap();
    }
    let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    exec.set_atomic_invocation(true);
    let handler: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
        ctx.set_at("natfb/a", "k", "v1")?;
        ctx.set_at("natfb/z", "k", "v1")?;
        Ok(b"ok".to_vec())
    });
    let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("anonymous"));
    spec.granted_data = true;
    exec.register_native_verb("natfb/{id}:go", spec, handler);
    let call =
        || exec.invoke("natfb/{id}:go", Some(VerbKind::Action), &crate::auth::Principal::anonymous(), Vec::new());
    let k = |p: &str| store.get_attrs(p).unwrap().get("k").and_then(|v| v.as_str().map(str::to_string));
    // Control: unfaulted, both writes land.
    call().expect("control: the native verb runs");
    assert_eq!(
        (k("natfb/a").as_deref(), k("natfb/z").as_deref()),
        (Some("v1"), Some("v1")),
        "control: both writes land"
    );
    for p in ["natfb/a", "natfb/z"] {
        store.put_attrs(p, &crate::store::Attrs::from([("k".to_string(), "v0".into())])).unwrap();
    }
    fs.set_fail_state_write_for(Some("natfb/z".into()));
    let r = call();
    fs.set_fail_state_write_for(None);
    assert!(
        matches!(r, Err(InvokeError::Unavailable(_))),
        "a refused commit fails the native verb with `unavailable`, observed {r:?}"
    );
    assert_eq!((k("natfb/a").as_deref(), k("natfb/z").as_deref()), (Some("v0"), Some("v0")), "neither target moved");
}

/// What the edge learns from a refused commit (ADR-0161 D21): a batch the store put back whole is a known
/// failure, so the request is not flagged; one whose rollback also failed may have left rows, so it is.
#[test]
fn fsb_a_rolled_back_commit_is_a_known_failure_and_a_failed_rollback_is_not() {
    use crate::wasm_exec::{InvokeError, NativeCtx, NativeHandler, NativeVerbSpec, VerbKind};
    let dir = tempfile::tempdir().unwrap();
    let fs = Arc::new(FsStore::open(dir.path()).unwrap());
    let store: Arc<dyn Store> = fs.clone();
    for p in ["natfc/a", "natfc/z"] {
        store.put_attrs(p, &crate::store::Attrs::from([("k".to_string(), "v0".into())])).unwrap();
    }
    let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    exec.set_atomic_invocation(true);
    let handler: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
        ctx.set_at("natfc/a", "k", "v1")?;
        ctx.set_at("natfc/z", "k", "v1")?;
        Ok(b"ok".to_vec())
    });
    let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("anonymous"));
    spec.granted_data = true;
    exec.register_native_verb("natfc/{id}:go", spec, handler);
    let call =
        || exec.invoke("natfc/{id}:go", Some(VerbKind::Action), &crate::auth::Principal::anonymous(), Vec::new());
    fs.set_fail_state_write_for(Some("natfc/z".into()));
    let (r, unknown) = crate::worker::run_in_request_context(call);
    assert!(matches!(r, Err(InvokeError::Unavailable(_))), "a refused commit is `unavailable`, observed {r:?}");
    assert!(!unknown, "the store put the batch back, so the outcome is known");
    fs.set_fail_undo(true);
    let (r, unknown) = crate::worker::run_in_request_context(call);
    assert!(matches!(r, Err(InvokeError::Unavailable(_))), "observed {r:?}");
    assert!(unknown, "the rollback failed, so the outcome is unknown");
}
