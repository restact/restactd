//! HTTP-shaped verbs under `RESTACT_ISOLATION=process` (ADR-0161 D10, D13): the parent answers what the
//! worker assembled, re-checks it against its own record, and publishes the worker's events only below 400.
//!
//! Every cell runs on both backends over one fixture: `examples/http-probe-gated` stored as a deployment record
//! in a filesystem store, so the in-process executor and a real worker process resolve the same record. The
//! worker is the built `restactd` behind a wrapper script that fixes `RESTACT_CONSISTENCY` (the level a
//! worker reads from its environment) and can hold the worker before it starts, which is where a redeploy
//! between the parent's lookup and the worker's start is made deterministic (no sleeps: the test waits on
//! the wrapper's own started marker). The in-process leg of each cell is the control.
//!
//! Wire shape the cells expect, which does not exist yet: `WireResponse.http` is
//! `{"status": u16, "headers": [[name, value], ...], "content_type": string|null}`, and the parent builds
//! `HttpOutcome` from it, never from `WireResponse.status`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::http_probe::gated_probe_bytes;
use super::*;
use crate::executors::Executor;
use crate::http_verb::frame::HttpOutcome;
use crate::http_verb::frame_tests::entry;
use crate::http_verb::webhook::account::CostAccount;
use crate::http_verb::{HttpDecl, Redirects};
use crate::store::{Attrs, FsStore, Store};
use crate::tests::compile_deploy_tests::{wait_for_file, PARK_LOOKS};
use crate::tests::compile_iso_tests::exit_of;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

const LEVELS: [&str; 3] = ["eventual", "conditional", "atomic-invocation"];
const ALL_IMPORTS: [&str; 5] = [
    "rest-act:plugin/request@0.1.0",
    "rest-act:plugin/response@0.1.0",
    "rest-act:plugin/object@0.1.0",
    "rest-act:plugin/compose@0.1.0",
    "rest-act:plugin/event@0.1.0",
];

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn who(s: &str) -> Principal {
    Principal { subject: Some(s.into()), ..Default::default() }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Be {
    InProc,
    Proc,
}

/// A wrapper that runs the built host as a worker with `level`, after waiting for `go` when held.
pub(super) fn worker_script(dir: &Path, level: &str, hold: Option<&Hold>, pg_url: Option<&str>) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let host = crate::tests::delegation_stamp_tests::host_binary().expect("restactd binary");
    let wait = hold
        .map(|h| {
            let (go, at) = (format!("'{}'", h.go.display()), format!("'{}'", dir.display()));
            format!(": > '{}'\n{}\n", h.started.display(), wait_for_file(&go, &at, PARK_LOOKS))
        })
        .unwrap_or_default();
    let script = dir.join("worker.sh");
    // A PostgreSQL worker reaches the store through the database the parent uses; the lib tests scrub it.
    let pg = pg_url
        .map(|u| format!("RESTACT_DATABASE_URL='{u}'\nRESTACT_PG_ALLOW_PLAINTEXT=1\nexport RESTACT_DATABASE_URL RESTACT_PG_ALLOW_PLAINTEXT\n"))
        .unwrap_or_default();
    let body = format!(
        "#!/bin/sh\nRESTACT_CONSISTENCY='{level}'\nexport RESTACT_CONSISTENCY\n{pg}{wait}exec '{}' \"$@\"\n",
        host.display()
    );
    std::fs::write(&script, body).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

/// The rendezvous with a worker the wrapper holds before it starts.
#[derive(Clone)]
pub(super) struct Hold {
    started: PathBuf,
    go: PathBuf,
}

impl Hold {
    fn new(dir: &Path) -> Hold {
        Hold { started: dir.join("worker-started"), go: dir.join("worker-go") }
    }
    /// Block until the wrapper is running (so the parent has resolved its record and pinned it).
    fn wait_started(&self) {
        for _ in 0..600 {
            if self.started.exists() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        panic!("the worker never started: the parent did not reach its spawn");
    }
    fn release(&self) {
        std::fs::write(&self.go, b"").unwrap();
    }
}

#[test]
fn a_held_worker_ends_by_itself_when_its_directory_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let hold = Hold::new(dir.path());
    let script = worker_script(dir.path(), "conditional", Some(&hold), None);
    let code = exit_of(&script, std::time::Duration::from_secs(10), || {
        hold.wait_started();
        std::fs::remove_dir_all(dir.path()).unwrap();
    });
    assert_eq!(code, Some(90), "a held worker outlived its test");
}

/// What a cell changes about the rig's executor and store.
#[derive(Default)]
pub(crate) struct Tune {
    pub(crate) quotas: Option<Arc<crate::quota::Quotas>>,
    pub(crate) storage_cap: Option<u64>,
    pub(crate) fault: bool,
    pub(crate) checks: Option<Arc<crate::site_checks::registry::SiteRegistry>>,
}

#[allow(dead_code)]
pub(crate) struct Rig {
    be: Be,
    exec: Arc<dyn Executor>,
    store: Arc<dyn Store>,
    bus: Arc<crate::events::EventBus>,
    quotas: Arc<crate::quota::Quotas>,
    dir: tempfile::TempDir,
    sha: String,
    hold: Option<Hold>,
    fault: Option<Arc<crate::tests::fault_store_tests::FaultStore>>,
    wasm: Option<Arc<WasmtimeExecutor>>,
}

impl Rig {
    fn new(be: Be, level: &str) -> Rig {
        Self::build(be, level, false, None, None, None, &Tune::default())
    }

    fn held(be: Be, level: &str) -> Rig {
        Self::build(be, level, true, None, None, None, &Tune::default())
    }

    /// `stub`: a shell snippet that stands in for the worker (it ignores stdin and prints a reply frame).
    fn stubbed(reply: &Value) -> Rig {
        Self::build(Be::Proc, "conditional", false, Some(reply.to_string()), Some(1), None, &Tune::default())
    }

    /// A held process rig over a PostgreSQL store; `url` is what the worker connects to.
    #[cfg_attr(not(feature = "postgres"), allow(dead_code))] // the PostgreSQL cell builds it
    pub(crate) fn held_on_pg(store: Arc<dyn Store>, url: &str) -> Rig {
        Self::build(Be::Proc, "conditional", true, None, None, Some((store, url.to_string())), &Tune::default())
    }

    /// A rig whose executor is tuned before it starts (its quota ledger, say) over a store holding `tune`'s storage cap.
    pub(crate) fn tuned(be: Be, level: &str, tune: &Tune) -> Rig {
        Self::build(be, level, false, None, None, None, tune)
    }

    #[allow(clippy::too_many_arguments)]
    fn build(
        be: Be,
        level: &str,
        hold: bool,
        stub: Option<String>,
        calls_cap: Option<u64>,
        pg: Option<(Arc<dyn Store>, String)>,
        tune: &Tune,
    ) -> Rig {
        let dir = tempfile::tempdir().expect("tempdir");
        let pg_url = pg.as_ref().map(|p| p.1.clone());
        let store: Arc<dyn Store> = match pg {
            Some((s, _)) => s,
            None => Arc::new(
                FsStore::open_with_caps(crate::store::fs_store_root(dir.path()), None, tune.storage_cap)
                    .expect("store"),
            ),
        };
        let fault = tune.fault.then(|| crate::tests::fault_store_tests::FaultStore::new(store.clone()));
        let store: Arc<dyn Store> = match &fault {
            Some(f) => f.clone(),
            None => store,
        };
        store.page_token_key(&[7u8; 32]).expect("page-token key");
        let bytes = gated_probe_bytes();
        let sha = crate::store::sha256_hex(&bytes);
        store.put_blob(&sha, &bytes).expect("probe blob");
        let mut inner = WasmtimeExecutor::new(store.clone()).expect("executor");
        inner.set_atomic_invocation(level == "atomic-invocation");
        if calls_cap.is_some() {
            inner.set_quotas(None, calls_cap);
        }
        if let Some(q) = &tune.quotas {
            inner.ctx.quotas = q.clone();
        }
        inner.set_site_checks(tune.checks.clone());
        let bus = inner.event_bus();
        let quotas = inner.ctx.quotas.clone();
        let hold = hold.then(|| Hold::new(dir.path()));
        let mut wasm = None;
        let exec: Arc<dyn Executor> = match be {
            Be::InProc => {
                let a = Arc::new(inner);
                wasm = Some(a.clone());
                a
            }
            Be::Proc => {
                let mut pe = crate::process_exec::ProcessExecutor::new(
                    inner,
                    pg_url.is_none().then(|| dir.path().to_str().unwrap().to_string()),
                )
                .expect("process executor");
                pe.set_confinement(None);
                pe.with_test_compile_child();
                let exe = match stub {
                    Some(reply) => {
                        use std::os::unix::fs::PermissionsExt;
                        let r = dir.path().join("reply.json");
                        std::fs::write(&r, crate::frames::reply_frame(reply.as_bytes())).unwrap();
                        let s = dir.path().join("stub-worker.sh");
                        std::fs::write(&s, format!("#!/bin/sh\ncat '{}'\n", r.display())).unwrap();
                        std::fs::set_permissions(&s, std::fs::Permissions::from_mode(0o755)).unwrap();
                        s
                    }
                    None => worker_script(dir.path(), level, hold.as_ref(), pg_url.as_deref()),
                };
                pe.set_exe(exe);
                Arc::new(pe)
            }
        };
        // The handler token is advertised, as a host with the switch on does; a worker takes the set from the request.
        exec.set_advertised_features(Arc::new(std::collections::BTreeSet::from([
            crate::http_verb::TOKEN_HANDLERS.to_string()
        ])));
        Rig { be, exec, store, bus, quotas, dir, sha, hold, fault, wasm }
    }

    /// Store `route` as the probe (or `bytes` under `sha`) and index it on the parent.
    fn put(&self, route: &str, kind: &str, http: Option<&HttpDecl>, calls: &[&str]) {
        self.put_record(route, kind, &self.sha, &ALL_IMPORTS, http, calls, json!({}));
    }

    #[allow(clippy::too_many_arguments)]
    fn put_record(
        &self,
        route: &str,
        kind: &str,
        sha: &str,
        imports: &[&str],
        http: Option<&HttpDecl>,
        calls: &[&str],
        extra: Value,
    ) {
        let mut v = json!({
            "route": route, "kind": kind, "sha256": sha,
            "fuel": 200_000_000u64, "memory_bytes": 32 * 1024 * 1024, "wall_clock_ms": 5_000,
            "allowed_calls": calls, "action_calls": if kind == "action" { calls.to_vec() } else { Vec::new() },
            "imports": imports, "owner": "alice",
            "read": ["owner"], "write": ["owner"], "execute": ["owner"],
        });
        if let Some(h) = http {
            v["http"] = serde_json::to_value(h).unwrap();
        }
        for (k, x) in extra.as_object().cloned().unwrap_or_default() {
            v[k] = x;
        }
        let rec: crate::store::DeploymentRecord = serde_json::from_value(v).expect("a deployment record");
        self.store.put_deployment(&rec).expect("store the record");
        self.exec.reload_route(route);
    }

    /// An `onChange` hook on `object`: `bytes` is a component importing `imports`.
    fn put_hook(&self, object: &str, bytes: &[u8], imports: &[&str]) {
        self.put_hook_as(object, bytes, imports, "alice");
    }

    /// As [`Self::put_hook`], registered by `owner`.
    fn put_hook_as(&self, object: &str, bytes: &[u8], imports: &[&str], owner: &str) {
        let sha = crate::store::sha256_hex(bytes);
        self.store.put_blob(&sha, bytes).expect("hook blob");
        self.put_record(&format!("{object}:onChange"), "action", &sha, imports, None, &[], json!({"owner": owner}));
    }

    #[cfg_attr(not(feature = "postgres"), allow(dead_code))]
    pub(crate) fn set_transport(&self, t: Arc<dyn crate::events::EventTransport>) {
        self.bus.set_transport(t);
    }

    fn seed(&self, path: &str, value: Option<&str>) {
        let mut a = Attrs::new();
        if let Some(v) = value {
            a.insert("value".into(), json!(v));
        }
        self.exec.object_put(path, &who("alice"), a, None).unwrap_or_else(|e| panic!("seed {path}: {e:?}"));
    }

    fn value(&self, path: &str) -> Option<String> {
        self.store.get_attrs(path).unwrap_or_default().get("value").and_then(|v| v.as_str().map(str::to_string))
    }

    fn fired(&self, marker: &str) -> bool {
        !self.store.get_attrs(marker).unwrap_or_default().is_empty()
    }

    fn events(&self, topic: &str) -> Vec<String> {
        // The verb's own events: the lifecycle announcements of a seed or a commit are not the subject.
        self.bus.subscribe(topic, 0).0.into_iter().map(|e| e.name).filter(|n| n == "note").collect()
    }

    fn http(&self, route: &str, ops: &[Value], method: &str) -> Result<HttpOutcome, InvokeError> {
        self.exec.invoke_http(route, None, &who("alice"), serde_json::to_vec(ops).unwrap(), entry(method))
    }

    /// [`Self::http`] under a request context, which is where the edge reads the claim's fate
    /// (`unknown_outcome`) and where the operator's listed origins come from.
    fn http_in(
        &self,
        ctx: &Arc<crate::request::RequestContext>,
        route: &str,
        ops: &[Value],
    ) -> Result<HttpOutcome, InvokeError> {
        crate::request::with_request(ctx.clone(), || self.http(route, ops, "POST"))
    }
}

/// A request context as the edge builds it, with the operator's listed redirect origins.
fn edge_ctx(origins: &[&str]) -> Arc<crate::request::RequestContext> {
    Arc::new(
        crate::request::RequestContext::new("POST", Vec::new())
            .with_redirect_origins(origins.iter().map(|o| o.to_string()).collect()),
    )
}

fn decl() -> HttpDecl {
    HttpDecl {
        request_query: Vec::new(),
        request_query_any: false,
        request_headers: Vec::new(),
        produces: Vec::new(),
        redirects: Redirects::None,
        verify: None,
    }
}

fn backends() -> [Be; 2] {
    [Be::InProc, Be::Proc]
}

fn status(v: u16) -> Value {
    json!({"op": "set-status", "value": v})
}
fn header(n: &str, v: &str) -> Value {
    json!({"op": "set-header", "name": n, "value": v})
}
fn ctype(v: &str) -> Value {
    json!({"op": "set-content-type", "value": v})
}
fn body(v: &str) -> Value {
    json!({"op": "body", "value": v})
}
fn set(v: &str) -> Value {
    json!({"op": "set", "value": v})
}
fn set_at(path: &str, v: &str) -> Value {
    json!({"op": "set-at", "path": path, "value": v})
}
fn publish(topic: &str, name: &str) -> Value {
    json!({"op": "publish", "topic": topic, "name": name})
}
fn set_at_if(path: &str, v: &str, expected: &str) -> Value {
    json!({"op": "set-at-if", "path": path, "value": v, "expected": expected})
}
fn remove(name: &str) -> Value {
    json!({"op": "remove", "name": name})
}
fn remove_at(path: &str, name: &str) -> Value {
    json!({"op": "remove-at", "path": path, "name": name})
}
fn compose(route: &str, input: &str) -> Value {
    json!({"op": "compose", "route": route, "input": input})
}

fn text(o: &HttpOutcome) -> String {
    String::from_utf8_lossy(&o.body).to_string()
}

/// The HTTP status, code and detail the edge would serve for a refusal, and its `Retry-After`.
pub(crate) fn served(e: InvokeError) -> (u16, String, String, Option<String>) {
    let resp = crate::http_util::invoke_error_to_problem("t/main:run", e);
    let retry = resp.headers().get("retry-after").and_then(|v| v.to_str().ok()).map(str::to_string);
    let status = resp.status().as_u16();
    let bytes = futures_executor_block(axum::body::to_bytes(resp.into_body(), 1 << 20)).expect("a body");
    let v: Value = serde_json::from_slice(&bytes).expect("a problem body");
    let code = v.get("restact_code").or_else(|| v.get("code")).and_then(Value::as_str).unwrap_or_default().to_string();
    let detail = v.get("detail").and_then(Value::as_str).unwrap_or_default().to_string();
    (status, code, detail, retry)
}

fn futures_executor_block<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(f)
}

/// One world per cell: a bound object and a foreign one (both holding `v0`), an event topic, a hook on each
/// object, and the HTTP action `<tag>/main:run` bound to the first.
struct W {
    route: String,
    bound: String,
    foreign: String,
    topic: String,
    mark_bound: String,
    mark_foreign: String,
}

fn world(r: &Rig, http: Option<HttpDecl>, calls: &[&str]) -> W {
    let t = format!("iso{}", NEXT.fetch_add(1, Ordering::SeqCst));
    let w = W {
        route: format!("{t}/main:run"),
        bound: format!("{t}/main"),
        foreign: format!("{t}/fx"),
        topic: format!("{t}/ev"),
        mark_bound: format!("{t}/mb"),
        mark_foreign: format!("{t}/mf"),
    };
    for p in [&w.bound, &w.foreign] {
        r.seed(p, Some("v0"));
    }
    r.seed(&w.topic, None);
    r.put(&w.route, "action", http.as_ref(), calls);
    for (obj, marker) in [(&w.bound, &w.mark_bound), (&w.foreign, &w.mark_foreign)] {
        r.put_hook(obj, &crate::wasm_exec::http_commit_tests::hook_guest(marker), &["rest-act:plugin/object@0.1.0"]);
    }
    w
}

fn writes(w: &W, code: Option<u16>) -> Vec<Value> {
    let mut v = vec![set("v1"), set_at(&w.foreign, "v2"), publish(&w.topic, "note")];
    v.extend(code.map(status));
    v.push(body("done"));
    v
}

// ---- the fixture itself ---------------------------------------------------------------------------------

/// Control for every cell: on each backend the stored probe runs a plain `invoke_http` and the worker sees
/// the same record, so a red cell below is the isolation gap and not the fixture.
#[test]
fn the_stored_probe_runs_on_both_backends() {
    for be in backends() {
        let r = Rig::new(be, "conditional");
        let w = world(&r, Some(decl()), &[]);
        let o =
            r.http(&w.route, &[body("hi")], "POST").unwrap_or_else(|e| panic!("[{be:?}] the probe did not run: {e:?}"));
        assert_eq!(text(&o), "hi", "[{be:?}]");
    }
}

// ---- the outcome carries what the verb set (T5b under isolation) ----------------------------------------

/// The parent's `HttpOutcome` carries the status, the header fields and the content type the verb set, as
/// the in-process backend does. Kills: a parent that answers 200 with no fields whatever the worker did.
#[test]
fn the_outcome_carries_the_status_the_header_fields_and_the_content_type() {
    for be in backends() {
        let r = Rig::new(be, "conditional");
        let d = HttpDecl { produces: vec!["text/csv".into()], ..decl() };
        let w = world(&r, Some(d), &[]);
        let o = r
            .http(&w.route, &[status(202), header("content-language", "en"), ctype("text/csv"), body("a,b")], "POST")
            .expect("runs");
        assert_eq!(o.status, 202, "[{be:?}] the status the verb set");
        assert!(
            o.headers.iter().any(|(n, v)| n == "content-language" && v == "en"),
            "[{be:?}] the header field: {:?}",
            o.headers
        );
        assert_eq!(o.content_type.as_deref(), Some("text/csv"), "[{be:?}] the content type");
        assert_eq!(text(&o), "a,b", "[{be:?}]");
        // Control: nothing set is a 200 with none of it.
        let o = r.http(&w.route, &[body("x")], "POST").expect("runs");
        assert_eq!((o.status, o.headers.is_empty(), o.content_type), (200, true, None), "[{be:?}] control");
    }
}

/// The assembled check runs under isolation: a redirect (`303`, an action's) without a `Location` and a `204` with a body are
/// refused `invalid-verb-response`, as in process. Kills: a parent that serves the worker's status unchecked.
#[test]
fn the_assembled_response_is_checked_under_isolation() {
    for be in backends() {
        let r = Rig::new(be, "conditional");
        let d = HttpDecl { redirects: Redirects::SameOrigin, ..decl() };
        let w = world(&r, Some(d), &[]);
        for (name, ops) in
            [("303 without Location", vec![status(303), body("")]), ("204 with a body", vec![status(204), body("x")])]
        {
            let e = r.http(&w.route, &ops, "POST").expect_err(&format!("[{be:?}] {name} must be refused"));
            let (s, code, _, _) = served(e);
            assert_eq!((s, code.as_str()), (500, "invalid-verb-response"), "[{be:?}] {name}");
        }
        // Controls: a 302 with a same-origin Location and a 204 without a body are served.
        let o =
            r.http(&w.route, &[status(303), header("location", "/elsewhere")], "POST").expect("a complete redirect");
        assert_eq!(o.status, 303, "[{be:?}] control");
        let o = r.http(&w.route, &[status(204)], "POST").expect("an empty 204");
        assert_eq!(o.status, 204, "[{be:?}] control");
    }
}

/// A refused setter's served detail is the first refusal, byte for byte the same on both backends.
#[test]
fn a_setters_refusal_is_served_with_the_same_detail_on_both_backends() {
    let mut details = Vec::new();
    for be in backends() {
        let r = Rig::new(be, "conditional");
        let w = world(&r, Some(decl()), &[]);
        let e = r
            .http(&w.route, &[header("set-cookie", "a=b"), header("x-other-bad", "v"), status(418), body("x")], "POST")
            .expect_err(&format!("[{be:?}] a refused setter refuses the response"));
        let (s, code, detail, _) = served(e);
        assert_eq!((s, code.as_str()), (500, "invalid-verb-response"), "[{be:?}]");
        assert!(detail.contains("set-cookie"), "[{be:?}] the first refusal is the one served: {detail}");
        details.push(detail);
    }
    assert_eq!(details[0], details[1], "the in-process and process backends serve the same detail");
}

// ---- the entry's method (T5a's deferred m2) -------------------------------------------------------------

/// The root frame sees the entry's method, and a lifecycle hook fired inside the call sees `POST`.
/// Kills: a worker whose root sees its kind's method instead of the entry's.
#[test]
fn the_root_sees_the_entrys_method_and_a_hook_inside_the_call_sees_post() {
    for be in backends() {
        for method in ["PUT", "PATCH", "DELETE"] {
            let r = Rig::new(be, "conditional");
            let w = world(&r, Some(decl()), &[]);
            // The bound object's hook records the method it sees as `m` on `hk/probe`.
            r.seed("hk/probe", None);
            let hook = crate::wasm_exec::invoke_http_tests::guest(
                true,
                crate::wasm_exec::invoke_http_tests::HOOK_RECORDS_METHOD,
            );
            r.put_hook(&w.bound, &hook, &["rest-act:plugin/request@0.1.0", "rest-act:plugin/object@0.1.0"]);
            let o = r.http(&w.route, &[json!({"op": "method"}), set("v1")], method).expect("runs");
            assert_eq!(text(&o), method, "[{be:?}] the root sees the entry's method");
            let m =
                r.store.get_attrs("hk/probe").unwrap_or_default().get("m").and_then(|v| v.as_str().map(str::to_string));
            assert_eq!(m.as_deref(), Some("POST"), "[{be:?}] {method}: the hook ran and saw the synthetic request");
        }
    }
}

// ---- the commit predicate under isolation (T6's cells) ------------------------------------------------------

/// A status of 400 or more discards the call tree's writes, its hooks and its events at every level; the body
/// is still served and the outcome carries the status. A 201 persists both writes and fires both hooks.
#[test]
fn a_409_discards_the_writes_hooks_and_events_and_a_201_commits_them_under_isolation() {
    for be in backends() {
        for level in LEVELS {
            let r = Rig::new(be, level);
            let w = world(&r, Some(decl()), &[]);
            let o = r.http(&w.route, &writes(&w, Some(409)), "POST").expect("runs");
            assert_eq!(o.status, 409, "[{be:?}/{level}] the status reaches the outcome");
            assert_eq!(text(&o), "done", "[{be:?}/{level}] the body is still served");
            assert_eq!(
                (r.value(&w.bound).as_deref(), r.value(&w.foreign).as_deref()),
                (Some("v0"), Some("v0")),
                "[{be:?}/{level}] writes discarded"
            );
            assert!(!r.fired(&w.mark_bound) && !r.fired(&w.mark_foreign), "[{be:?}/{level}] no hook fired");
            assert!(
                r.events(&w.topic).is_empty() && r.events(&w.bound).is_empty() && r.events(&w.foreign).is_empty(),
                "[{be:?}/{level}] no event published"
            );

            let o = r.http(&w.route, &writes(&w, Some(201)), "POST").expect("runs");
            assert_eq!(o.status, 201, "[{be:?}/{level}]");
            assert_eq!(
                (r.value(&w.bound).as_deref(), r.value(&w.foreign).as_deref()),
                (Some("v1"), Some("v2")),
                "[{be:?}/{level}] a 201 commits"
            );
            assert!(r.fired(&w.mark_bound) && r.fired(&w.mark_foreign), "[{be:?}/{level}] hooks fired");
            assert_eq!(
                r.events(&w.topic),
                vec!["note".to_string()],
                "[{be:?}/{level}] the buffered event is published after the commit"
            );
        }
    }
}

/// `remove` and `remove-at` are buffered: discarded on a 4xx, applied on a 2xx.
#[test]
fn remove_and_remove_at_are_buffered_under_isolation() {
    for be in backends() {
        for level in LEVELS {
            for (code, removed) in [(409u16, false), (201, true)] {
                let r = Rig::new(be, level);
                let w = world(&r, Some(decl()), &[]);
                let o = r
                    .http(
                        &w.route,
                        &[remove("value"), remove_at(&w.foreign, "value"), status(code), body("done")],
                        "POST",
                    )
                    .expect("runs");
                assert_eq!((o.status, text(&o).as_str()), (code, "done"), "[{be:?}/{level}]");
                let want = if removed { None } else { Some("v0") };
                assert_eq!(
                    (r.value(&w.bound).as_deref(), r.value(&w.foreign).as_deref()),
                    (want, want),
                    "[{be:?}/{level}] {code}"
                );
            }
        }
    }
}

/// Kills: an `update-at` that commits from a discarded frame or creates an object in the worker, and a
/// compare-and-swap from an HTTP frame.
#[test]
fn update_at_is_held_and_never_creates_under_isolation() {
    for be in backends() {
        for level in LEVELS {
            for (code, value) in [(409u16, "v0"), (201, "u1")] {
                let r = Rig::new(be, level);
                let w = world(&r, Some(decl()), &[]);
                let free = format!("{}-free", w.foreign);
                let ops = [
                    json!({"op": "update-at", "value": "u1"}),
                    json!({"op": "update-at", "path": w.foreign, "value": "u1"}),
                    json!({"op": "update-at", "path": free, "value": "u1"}),
                    json!({"op": "update-at-if", "path": w.foreign, "value": "u2", "expected": "v0"}),
                    status(code),
                ];
                let o = r.http(&w.route, &ops, "POST").expect("runs");
                let t = text(&o);
                assert!(t.starts_with("ERR:not-found:"), "[{be:?}/{level}] the free path: {t}");
                assert!(t.contains(";ERR:unsupported-consistency:"), "[{be:?}/{level}] update-at-if: {t}");
                assert_eq!(
                    (r.value(&w.bound).as_deref(), r.value(&w.foreign).as_deref()),
                    (Some(value), Some(value)),
                    "[{be:?}/{level}] {code}"
                );
                assert!(r.store.get_attrs(&free).unwrap_or_default().is_empty(), "[{be:?}/{level}] nothing made");
            }
        }
    }
}

/// Kills: a worker that removes beneath an HTTP frame, in the root or in a function it composes.
#[test]
fn remove_at_if_is_refused_beneath_an_http_frame_under_isolation() {
    for be in backends() {
        for level in LEVELS {
            let r = Rig::new(be, level);
            r.put("cm/fun:peek", "function", None, &[]);
            r.seed("cm/fun", None);
            let w = world(&r, Some(decl()), &["cm/fun:peek"]);
            let op = json!({"op": "remove-at-if", "path": w.foreign, "name": "value", "expected": "v0"});
            let t = text(&r.http(&w.route, std::slice::from_ref(&op), "POST").expect("runs"));
            assert!(t.starts_with("ERR:unsupported-consistency:"), "[{be:?}/{level}] {t}");
            let child = serde_json::to_string(&[op]).unwrap();
            let t = text(&r.http(&w.route, &[compose("cm/fun:peek", &child)], "POST").expect("runs"));
            assert!(t.starts_with("ERR:forbidden-side-effect:"), "[{be:?}/{level}] composed: {t}");
            assert_eq!(r.value(&w.foreign).as_deref(), Some("v0"), "[{be:?}/{level}] nothing removed");
        }
    }
}

/// An object deleted after the parent resolved the call and before the worker ran it is not made again.
#[test]
fn an_object_deleted_before_the_worker_starts_is_not_found_to_update_at() {
    for level in LEVELS {
        let r = Rig::held(Be::Proc, level);
        let w = world(&r, Some(decl()), &[]);
        let hold = r.hold.clone().expect("held");
        let (exec, route) = (r.exec.clone(), w.route.clone());
        let ops = [json!({"op": "update-at", "path": w.foreign, "value": "u1"})];
        let h = std::thread::spawn(move || {
            exec.invoke_http(&route, None, &who("alice"), serde_json::to_vec(&ops).unwrap(), entry("POST"))
        });
        hold.wait_started();
        r.exec.object_delete(&w.foreign, &who("alice"), false, None).expect("delete");
        hold.release();
        let o = h.join().unwrap().expect("runs");
        assert!(text(&o).starts_with("ERR:not-found:"), "[{level}] {}", text(&o));
        assert!(r.store.get_attrs(&w.foreign).unwrap_or_default().is_empty(), "[{level}] nothing made");
    }
}

/// `update-at` and `update-at-if` from a function the HTTP verb composes are a function's write, matching value or
/// not. Kills: a worker that compares or writes beneath an HTTP frame.
#[test]
fn an_update_from_a_function_an_http_verb_composes_writes_nothing_under_isolation() {
    for be in backends() {
        for level in LEVELS {
            let r = Rig::new(be, level);
            r.put("cm/fun:peek", "function", None, &[]);
            r.seed("cm/fun", None);
            let w = world(&r, Some(decl()), &["cm/fun:peek"]);
            let ops = [
                json!({"op": "update-at", "path": w.foreign, "value": "u1"}),
                body("|"),
                json!({"op": "update-at-if", "path": w.foreign, "value": "u2", "expected": "v0"}),
            ];
            let child = serde_json::to_string(&ops).unwrap();
            let t = text(&r.http(&w.route, &[compose("cm/fun:peek", &child)], "POST").expect("runs"));
            let parts: Vec<&str> = t.split('|').collect();
            assert!(
                parts.len() == 2 && parts.iter().all(|p| p.starts_with("ERR:forbidden-side-effect:")),
                "[{be:?}/{level}] {t}"
            );
            assert_eq!(r.value(&w.foreign).as_deref(), Some("v0"), "[{be:?}/{level}] nothing written");
        }
    }
}

// ---- an object deleted between the verb's update and its commit ----------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
enum Meanwhile {
    Nothing,
    Deleted,
    Recreated,
}

/// One isolated action call that holds an update of the bound or the foreign object beside a `set` of the bound one,
/// on a host whose site check does `meanwhile` to the updated object when it is asked. A check on an action's answer runs in the parent after the
/// verb returned and before the worker commits.
fn update_then_commit(level: &str, target_bound: bool, meanwhile: Meanwhile) {
    use crate::site_checks::registry::{Served, SiteRegistry};
    use crate::site_checks::{Hook, Scope, SiteKind, SiteResult, Skip};
    use crate::HostBuilder;

    let at = format!("[{level} bound={target_bound} {meanwhile:?}]");
    type Target = (std::sync::Weak<dyn Executor>, Arc<dyn Store>, String, String);
    let target: Arc<std::sync::OnceLock<Target>> = Arc::default();
    // What each run of the check on the root answer saw, then the target's events when it was done.
    type Asked = Arc<Mutex<Vec<(bool, Vec<String>)>>>;
    let asked: Asked = Arc::default();
    let bus: Arc<std::sync::OnceLock<Arc<crate::events::EventBus>>> = Arc::default();
    let (t, a, b) = (target.clone(), asked.clone(), bus.clone());
    let hook = Hook::new(move |res: &SiteResult<'_>| {
        let Some((exec, store, route, path)) = t.get() else { return true };
        if res.kind() != SiteKind::Action || res.route() != route {
            return true;
        }
        let there = !store.get_attrs(path).unwrap_or_default().is_empty();
        if meanwhile != Meanwhile::Nothing {
            let exec = exec.upgrade().expect("the executor");
            exec.object_delete(path, &who("alice"), false, None).expect("delete");
            if meanwhile == Meanwhile::Recreated {
                let again = Attrs::from([("value".to_string(), json!("new"))]);
                exec.object_put(path, &who("alice"), again, None).expect("create again");
            }
        }
        a.lock().unwrap().push((there, announced(b.get().expect("bus"), path)));
        true
    })
    .skip([Skip::Objects, Skip::Listings, Skip::Events]);
    let list = HostBuilder::new().register_site_check(Scope::under("/"), "v1", hook).site_checks;
    let checks = SiteRegistry::build(&list, Served { process_isolation: true }).expect("a valid list");
    let r = Rig::tuned(Be::Proc, level, &Tune { checks, ..Tune::default() });
    let w = world(&r, None, &[]);
    let updated = if target_bound { &w.bound } else { &w.foreign };
    for (obj, marker) in [(&w.bound, &w.mark_bound), (&w.foreign, &w.mark_foreign)] {
        let guest = crate::wasm_exec::http_commit_tests::hook_guest(&format!("{marker}b"));
        let sha = crate::store::sha256_hex(&guest);
        r.store.put_blob(&sha, &guest).expect("hook blob");
        let imports = ["rest-act:plugin/object@0.1.0"];
        r.put_record(&format!("{obj}:onCreate"), "action", &sha, &imports, None, &[], json!({}));
    }
    bus.set(r.bus.clone()).ok().expect("set once");
    target.set((Arc::downgrade(&r.exec), r.store.clone(), w.route.clone(), updated.clone())).ok().expect("set once");

    let held = if target_bound {
        [set("o1"), json!({"op": "update-at", "value": "u1"})]
    } else {
        [json!({"op": "update-at", "path": updated, "value": "u1"}), set("o1")]
    };
    let ops = serde_json::to_vec(&held).unwrap();
    let out = r.exec.invoke(&w.route, Some(VerbKind::Action), &who("alice"), ops);

    let asked = asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 1, "{at} the check ran once on the call's answer: {out:?}");
    assert!(asked[0].0, "{at} the object was there when the check ran");
    let mine = if target_bound { &w.mark_bound } else { &w.mark_foreign };
    if meanwhile == Meanwhile::Deleted {
        let (status, code, _, _) = served(out.expect_err(&format!("{at} the call must fail")));
        assert_eq!((status, code.as_str()), (409, "conflict"), "{at}");
        assert!(r.store.get_attrs(updated).unwrap_or_default().is_empty(), "{at} no object was made");
        if !target_bound {
            assert_eq!(r.value(&w.bound).as_deref(), Some("v0"), "{at} the other held write");
            assert!(!r.fired(&w.mark_bound), "{at} a hook of the other held write fired");
        }
        assert_eq!(announced(&r.bus, updated), asked[0].1, "{at} no onChange or onCreate");
        assert!(!r.fired(mine) && !r.fired(&format!("{mine}b")), "{at} a hook fired on the deleted object");
    } else {
        out.unwrap_or_else(|e| panic!("{at} {e:?}"));
        assert_eq!(r.value(updated).as_deref(), Some("u1"), "{at} the update");
        if !target_bound {
            assert_eq!(r.value(&w.bound).as_deref(), Some("o1"), "{at} the other write");
        }
        // The hook and the event the deleted leg denies do happen here. A topic deleted during the run keeps none
        // of the worker's events, even when the object was created again (ADR-0156 D8).
        assert!(r.fired(mine), "{at} the onChange hook ran");
        if meanwhile == Meanwhile::Nothing {
            assert!(announced(&r.bus, updated).len() > asked[0].1.len(), "{at} an event for the update");
        }
    }
}

/// The lifecycle events published on `path`.
fn announced(bus: &crate::events::EventBus, path: &str) -> Vec<String> {
    let all = bus.subscribe(path, 0).0.into_iter().map(|e| e.name);
    all.filter(|n| n == "onChange" || n == "onCreate").collect()
}

/// What the black-box suite cannot show: the event and the hooks, a re-creation, and another object held at
/// atomic-invocation.
/// Kills: a commit after a worker's call that creates the deleted object, stores the frame's other held writes,
/// or loses the refusal on the way back to the parent.
#[test]
fn an_object_deleted_between_a_calls_update_and_its_commit_is_a_conflict_under_isolation() {
    for meanwhile in [Meanwhile::Nothing, Meanwhile::Deleted, Meanwhile::Recreated] {
        update_then_commit("conditional", true, meanwhile);
        update_then_commit("atomic-invocation", false, meanwhile);
    }
}

/// `set-at-if` in an HTTP frame is `unsupported-consistency` and writes nothing, at every level.
#[test]
fn set_at_if_is_unsupported_in_an_http_frame_under_isolation() {
    for be in backends() {
        for level in LEVELS {
            let r = Rig::new(be, level);
            let w = world(&r, Some(decl()), &[]);
            let o = r.http(&w.route, &[set_at_if(&w.foreign, "v9", "v0")], "POST").expect("runs");
            assert!(text(&o).starts_with("ERR:unsupported-consistency:"), "[{be:?}/{level}] {}", text(&o));
            assert_eq!(r.value(&w.foreign).as_deref(), Some("v0"), "[{be:?}/{level}] nothing written");
        }
    }
}

/// A compose from an HTTP frame to an action, or through a `*:` pattern, is refused `forbidden-side-effect`
/// and the callee does not run; an exact edge to a function runs. Callees are the probe itself.
#[test]
fn an_http_frame_may_not_compose_an_action_or_a_star_edge_under_isolation() {
    for be in backends() {
        for level in LEVELS {
            let r = Rig::new(be, level);
            r.put("cm/act:go", "action", None, &[]);
            r.put("cm/fun:peek", "function", None, &[]);
            r.seed("cm/act", None);
            r.seed("cm/fun", None);
            let w = world(&r, Some(decl()), &["cm/act:go", "*:peek"]);
            let exact = world(&r, Some(decl()), &["cm/fun:peek"]);
            let act_input = serde_json::to_string(&[set_at(&w.foreign, "v2")]).unwrap();
            let fun_input = serde_json::to_string(&[body("ran")]).unwrap();

            let t = text(&r.http(&w.route, &[compose("cm/act:go", &act_input)], "POST").expect("runs"));
            assert!(
                t.contains("ERR:forbidden-side-effect:")
                    && t.contains("an HTTP verb may call only functions in this version"),
                "[{be:?}/{level}] {t}"
            );
            assert_eq!(r.value(&w.foreign).as_deref(), Some("v0"), "[{be:?}/{level}] the action did not run");

            let t = text(&r.http(&w.route, &[compose("cm/fun:peek", &fun_input)], "POST").expect("runs"));
            assert!(
                t.contains("ERR:forbidden-side-effect:") && t.contains("'*:' pattern") && !t.contains("ran"),
                "[{be:?}/{level}] {t}"
            );

            let t = text(&r.http(&exact.route, &[compose("cm/fun:peek", &fun_input)], "POST").expect("runs"));
            assert_eq!(t, "ran", "[{be:?}/{level}] control: an exact edge to a function is admitted");
        }
    }
}

// ---- events and the floor (D10) -----------------------------------------------------------------------------

/// An event buffered before a `$policy` change that lands while the frame is running is dropped with a
/// sequence-0 gap, and one on an untouched topic is kept. The change lands after the parent has reserved its
/// mark and before the worker starts, so the parent's mark, not the worker's, is what governs.
pub(crate) struct FloorOut {
    pub(crate) topic: String,
    pub(crate) other: String,
    pub(crate) before: String,
    pub(crate) topic_live: Vec<(u64, String)>,
    pub(crate) status: u16,
}

fn policy_change(r: &Rig, topic: &str) {
    let mut a = Attrs::new();
    a.insert("$policy".into(), json!(r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#));
    r.exec.object_put(topic, &who("alice"), a, None).expect("a $policy change by the owner");
}

/// A held frame that publishes on a topic and on an untouched one, with a `$policy` change on the first
/// landing after the parent has pinned and reserved its mark and before the worker starts; then a frame
/// after a change made before it began.
pub(crate) fn floor_across_a_policy_change(r: &Rig) -> FloorOut {
    let w = world(r, Some(decl()), &[]);
    let other = format!("{}-o", w.topic);
    r.seed(&other, None);
    let (_, mut rx) = r.bus.subscribe(&w.topic, 0);
    let ops = vec![publish(&w.topic, "note"), publish(&other, "note"), status(201), body("done")];
    let hold = r.hold.clone().unwrap();
    let exec = r.exec.clone();
    let route = w.route.clone();
    let h = std::thread::spawn(move || {
        exec.invoke_http(&route, None, &who("alice"), serde_json::to_vec(&ops).unwrap(), entry("POST"))
    });
    hold.wait_started();
    policy_change(r, &w.topic);
    hold.release();
    let o = h.join().unwrap().expect("runs");
    let mut frames = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        frames.push((ev.seq, ev.name));
    }
    // The control: the change comes first, the frame starts after it (the held rig no longer holds).
    let before = world(r, Some(decl()), &[]);
    policy_change(r, &before.topic);
    r.http(&before.route, &[publish(&before.topic, "note"), status(201), body("done")], "POST").expect("runs");
    FloorOut { topic: w.topic, other, before: before.topic, topic_live: frames, status: o.status }
}

/// An event buffered before a `$policy` change that lands while the frame is running is dropped with a
/// sequence-0 gap, and one on an untouched topic is kept. The change lands after the parent has reserved its
/// mark and before the worker starts, so the parent's mark, not the worker's, is what governs.
#[test]
fn an_event_published_across_a_policy_change_is_dropped_with_a_gap_under_isolation() {
    let r = Rig::held(Be::Proc, "conditional");
    let f = floor_across_a_policy_change(&r);
    assert!(
        !r.events(&f.topic).contains(&"note".to_string()),
        "the event built before the change was published across it"
    );
    assert!(
        f.topic_live.iter().any(|x| x.0 == 0 && x.1 == "gap"),
        "its subscriber got no seq-0 gap: {:?}",
        f.topic_live
    );
    assert_eq!(r.events(&f.other).len(), 1, "control: the topic no change touched keeps its event");
    assert_eq!(r.events(&f.before).len(), 1, "control: a change made before the frame started does not drop its event");
    assert_eq!(f.status, 201, "the outcome carries the status");
}

// ---- the pin (D13) -----------------------------------------------------------------------------------------

/// Run a held frame whose stored record is rewritten after the parent has pinned it and before the worker
/// starts. Returns the error, which must be the retryable 503.
fn redeployed_between(
    r: &Rig,
    w: &W,
    ops: Vec<Value>,
    rewrite: impl FnOnce(),
) -> (InvokeError, Arc<crate::request::RequestContext>) {
    let hold = r.hold.clone().expect("a held rig");
    let exec = r.exec.clone();
    let route = w.route.clone();
    let ctx = edge_ctx(&[]);
    let ctx2 = ctx.clone();
    let h = std::thread::spawn(move || {
        crate::request::with_request(ctx2, || {
            exec.invoke_http(&route, None, &who("alice"), serde_json::to_vec(&ops).unwrap(), entry("POST"))
        })
    });
    hold.wait_started();
    rewrite();
    hold.release();
    (h.join().unwrap().expect_err("a frame whose deployment changed while it was starting must not run"), ctx)
}

fn assert_retryable_503(e: InvokeError) {
    let (s, code, detail, retry) = served(e);
    assert_eq!((s, code.as_str()), (503, "unavailable"));
    assert_eq!(retry.as_deref(), Some("1"), "Retry-After: 1");
    assert_eq!(detail, "the verb's deployment changed while this request was starting; retry");
}

/// A redeploy between the parent's lookup and the worker's start: `503` with `Retry-After: 1`, no write, no
/// hook, no event, and the claim the edge holds is released (the refusal is the one that means "never ran").
/// Kills: a worker that runs the new record under the old pin.
#[test]
fn a_redeploy_between_the_lookup_and_the_start_is_a_retryable_503_that_ran_nothing() {
    let r = Rig::held(Be::Proc, "atomic-invocation");
    let w = world(&r, Some(decl()), &[]);
    let (e, ctx) = redeployed_between(&r, &w, writes(&w, Some(201)), || {
        r.put_record(
            &w.route,
            "action",
            &r.sha,
            &ALL_IMPORTS,
            Some(&decl()),
            &[],
            json!({"description": "redeployed"}),
        );
    });
    assert_retryable_503(e);
    assert!(!ctx.unknown_outcome(), "the verb never ran, so the edge releases its claim");
    assert_eq!(
        (r.value(&w.bound).as_deref(), r.value(&w.foreign).as_deref()),
        (Some("v0"), Some("v0")),
        "no persisted write"
    );
    assert!(!r.fired(&w.mark_bound) && !r.fired(&w.mark_foreign), "no hook fired");
    assert!(r.events(&w.topic).is_empty(), "no event published");
}

/// A redeploy that narrows what the verb may answer (it declared `text/csv`, the new record does not) never
/// yields persisted writes with a `500`: the worker refuses on the pin, before any guest code.
#[test]
fn a_narrowing_redeploy_never_yields_persisted_writes_with_a_500() {
    let r = Rig::held(Be::Proc, "conditional");
    let wide = HttpDecl { produces: vec!["text/csv".into()], ..decl() };
    let w = world(&r, Some(wide), &[]);
    let ops = vec![set("v1"), set_at(&w.foreign, "v2"), ctype("text/csv"), body("a,b")];
    let (e, ctx) = redeployed_between(&r, &w, ops, || {
        r.put_record(&w.route, "action", &r.sha, &ALL_IMPORTS, Some(&decl()), &[], json!({}));
    });
    assert_retryable_503(e);
    assert!(!ctx.unknown_outcome(), "the verb never ran, so the edge releases its claim");
    assert_eq!(
        (r.value(&w.bound).as_deref(), r.value(&w.foreign).as_deref()),
        (Some("v0"), Some("v0")),
        "no persisted write"
    );
}

/// Control for the two above: with no rewrite the same held frame runs and commits.
#[test]
fn an_unchanged_deployment_passes_the_pin() {
    let r = Rig::held(Be::Proc, "conditional");
    let w = world(&r, Some(decl()), &[]);
    let hold = r.hold.clone().unwrap();
    let exec = r.exec.clone();
    let route = w.route.clone();
    let ops = writes(&w, Some(201));
    let h = std::thread::spawn(move || {
        exec.invoke_http(&route, None, &who("alice"), serde_json::to_vec(&ops).unwrap(), entry("POST"))
    });
    hold.wait_started();
    hold.release();
    h.join().unwrap().expect("runs");
    assert_eq!(r.value(&w.bound).as_deref(), Some("v1"));
}

// ---- a forged worker (D13 "the parent's check", "one-way trust") --------------------------------------------

fn forged(http: Value, extra: Value) -> Value {
    let mut v = json!({"ok": true, "output_b64": "", "consumed_fuel": 0, "http": http});
    for (k, x) in extra.as_object().cloned().unwrap_or_default() {
        v[k] = x;
    }
    v
}

fn forged_rig(reply: &Value) -> (Rig, W) {
    let r = Rig::stubbed(reply);
    let w = world(&r, Some(decl()), &[]);
    (r, w)
}

/// The parent re-validates the worker's assembled response against its own record: a status the verb may
/// not set (401), a `Set-Cookie` header, a `Location` on a `200`, and an `application/problem+json` content
/// type are each turned into `500 invalid-verb-response`, never served.
/// Kills: a parent that trusts `WireResponse.http`, or that still reads `WireResponse.status`.
#[test]
fn a_forged_worker_answer_is_turned_into_a_500_invalid_verb_response() {
    let cases = [
        ("status 401", json!({"status": 401, "headers": [], "content_type": null})),
        ("a Set-Cookie header", json!({"status": 200, "headers": [["set-cookie", "a=b"]], "content_type": null})),
        ("a problem+json type", json!({"status": 200, "headers": [], "content_type": "application/problem+json"})),
        ("a Location on a 200", json!({"status": 200, "headers": [["location", "/x"]], "content_type": null})),
    ];
    for (name, http) in cases {
        let (r, w) = forged_rig(&forged(http, json!({})));
        let ctx = edge_ctx(&[]);
        let e = r.http_in(&ctx, &w.route, &[body("x")]).expect_err(&format!("{name} must not be served"));
        let (s, code, _, _) = served(e);
        assert_eq!((s, code.as_str()), (500, "invalid-verb-response"), "{name}");
        assert!(ctx.unknown_outcome(), "{name}: the worker may have committed, so the edge accepts the claim");
    }
    // Control: an honest answer through the same stub is served, so the refusals above are the check's.
    let (r, w) = forged_rig(&forged(
        json!({"status": 201, "headers": [["content-language", "en"]], "content_type": null}),
        json!({}),
    ));
    let ctx = edge_ctx(&[]);
    let o = r.http_in(&ctx, &w.route, &[body("x")]).expect("an honest answer");
    assert_eq!(o.status, 201, "control");
    assert!(!ctx.unknown_outcome(), "control: an honest answer leaves the claim to the edge's ordinary rule");
}

/// The status the parent serves is `http.status`, never the worker's top-level `status`, and a forged
/// account or mark in the reply changes nothing: the debit lands on the entry's real account, and no other
/// key is billed.
#[test]
fn a_forged_account_mark_or_status_in_the_reply_changes_nothing() {
    let reply = forged(
        json!({"status": 201, "headers": [], "content_type": null, "cost_account": {"Webhook": "mallory"}, "mark": "forged"}),
        json!({"status": 418, "cost_account": {"Principal": "mallory"}, "mark": "forged", "http_entry": {"cost_account": {"Webhook": "mallory"}, "mark": "forged"}}),
    );
    let (r, w) = forged_rig(&reply);
    assert!(
        r.quotas.exceeded("acct-x").is_none() && r.quotas.exceeded("evil").is_none(),
        "control: nothing is debited yet"
    );
    let o = r
        .exec
        .invoke_http(
            &w.route,
            None,
            &who("alice"),
            serde_json::to_vec(&[body("x")]).unwrap(),
            entry("POST").with_account(CostAccount::principal("acct-x")),
        )
        .expect("runs");
    assert!(r.quotas.exceeded("acct-x").is_some(), "the debit landed on the entry's account");
    assert!(r.quotas.exceeded("evil").is_none(), "the forged account was never billed");
    assert_eq!(o.status, 201, "the status is http.status, not the top-level 418");
    let none = (0, 0);
    assert_eq!(r.quotas.account_usage(&CostAccount::webhook("mallory")), none, "a typed webhook forge bills nothing");
    assert_eq!(
        r.quotas.account_usage(&CostAccount::principal("mallory")),
        none,
        "a typed principal forge bills nothing"
    );
    assert_eq!(r.quotas.account_egress_usage(&CostAccount::webhook("mallory")), (0, 0, 0), "nor does it tally egress");
}

/// The parent publishes the worker's events only when the re-validated status is below 400.
#[test]
fn the_parent_publishes_a_workers_events_only_below_400() {
    for (code, published) in [(409u16, false), (201, true)] {
        let (r, w) = {
            let r = Rig::stubbed(&json!({}));
            let w = world(&r, Some(decl()), &[]);
            let ev = json!([[w.topic, "note", "{}", true]]);
            let reply = forged(json!({"status": code, "headers": [], "content_type": null}), json!({"events": ev}));
            std::fs::write(r.dir.path().join("reply.json"), crate::frames::reply_frame(reply.to_string().as_bytes()))
                .unwrap();
            (r, w)
        };
        let o = r.http(&w.route, &[body("x")], "POST").expect("runs");
        assert_eq!(
            r.events(&w.topic).contains(&"note".to_string()),
            published,
            "status {code}: the worker's event is {}",
            if published { "published" } else { "dropped" }
        );
        assert_eq!(o.status, code);
    }
}

/// A reply the parent refuses publishes none of its events: the worker may have committed, but a breach is
/// not a status below 400. Kills: a breach arm that leaves the events to the republish loop.
#[test]
fn a_breaching_reply_publishes_none_of_its_events() {
    let cases = [
        ("status 401", json!({"status": 401, "headers": [], "content_type": null})),
        ("a Set-Cookie header", json!({"status": 200, "headers": [["set-cookie", "a=b"]], "content_type": null})),
    ];
    for (name, http) in cases {
        let r = Rig::stubbed(&json!({}));
        let w = world(&r, Some(decl()), &[]);
        let reply = forged(http, json!({"events": json!([[w.topic, "note", "{}", true]])}));
        std::fs::write(r.dir.path().join("reply.json"), crate::frames::reply_frame(reply.to_string().as_bytes()))
            .unwrap();
        let e = r.http(&w.route, &[body("x")], "POST").expect_err(name);
        assert_eq!(served(e).1, "invalid-verb-response", "{name}");
        assert!(!r.events(&w.topic).contains(&"note".to_string()), "{name}: the breaching reply's event was published");
    }
}

/// The operator's listed redirect origins reach an isolated worker through the hand-over, so a `303` to a listed
/// origin is served on both backends, an unlisted one is `500 invalid-verb-response`, and with no origins
/// listed the same `Location` is refused. Kills: a hand-over that sends no origins.
#[test]
fn listed_redirect_origins_hold_under_isolation() {
    for be in backends() {
        let r = Rig::new(be, "conditional");
        let d = HttpDecl { redirects: Redirects::ListedOrigins, ..decl() };
        let w = world(&r, Some(d), &[]);
        let go = |ctx: &Arc<crate::request::RequestContext>, url: &str| {
            r.http_in(ctx, &w.route, &[status(303), header("location", url), body("")])
        };
        let listed = edge_ctx(&["https://ok.example"]);
        let o = go(&listed, "https://ok.example/x")
            .unwrap_or_else(|e| panic!("[{be:?}] a listed origin was refused: {e:?}"));
        assert_eq!(o.status, 303, "[{be:?}]");
        assert!(
            o.headers.iter().any(|(n, v)| n == "location" && v.starts_with("https://ok.example")),
            "[{be:?}] {:?}",
            o.headers
        );
        let e = go(&listed, "https://evil.example/x").expect_err("an unlisted origin");
        let (st, code, _, _) = served(e);
        assert_eq!((st, code.as_str()), (500, "invalid-verb-response"), "[{be:?}] unlisted");
        let e = go(&edge_ctx(&[]), "https://ok.example/x").expect_err("no origins listed");
        assert_eq!(served(e).1, "invalid-verb-response", "[{be:?}] none listed");
    }
}

/// A `#f` Location keeps the request's query, which counts against the 8192-byte header total, and the worker
/// holds that query masked: both backends serve exactly 8192 bytes, and refuse one byte more without committing or
/// marking the outcome unknown. Kills: a mask that encodes shorter than the request's own query.
#[test]
fn a_fragment_location_meets_the_header_total_alike_on_both_backends() {
    let mut refusals = Vec::new();
    for be in backends() {
        let r = Rig::new(be, "conditional");
        let w = world(&r, Some(decl()), &[]);
        let path = format!("/act/{}", w.route);
        // `'` is sent as `%27`; the pad brings the field name and value to exactly 8192 bytes.
        let pad = 8192 - "location".len() - path.len() - "?".len() - 3 * 2000 - "#f".len();
        let go = |ctx: &Arc<crate::request::RequestContext>, pad: usize, value: &str| {
            let target = format!("{path}?{}{}", "'".repeat(2000), "a".repeat(pad));
            let ops = [set(value), status(201), header("location", "#f"), body("")];
            let e = entry("POST").with_target(&target);
            let input = serde_json::to_vec(&ops).unwrap();
            crate::request::with_request(ctx.clone(), || r.exec.invoke_http(&w.route, None, &who("alice"), input, e))
        };
        let o =
            go(&edge_ctx(&[]), pad, "v1").unwrap_or_else(|e| panic!("[{be:?}] 8192 bytes are within the total: {e:?}"));
        let sent: usize = o.headers.iter().map(|(n, v)| n.len() + v.len()).sum();
        assert_eq!(sent, 8192, "[{be:?}]");
        let ctx = edge_ctx(&[]);
        let (st, code, detail, _) = served(go(&ctx, pad + 1, "v2").expect_err("one byte over the total"));
        assert_eq!((st, code.as_str()), (500, "invalid-verb-response"), "[{be:?}] {detail}");
        assert!(!ctx.unknown_outcome(), "[{be:?}] a plain refusal, not a worker-integrity breach");
        assert_eq!(r.value(&w.bound).as_deref(), Some("v1"), "[{be:?}] the refused run committed nothing");
        refusals.push(detail);
    }
    assert_eq!(refusals[0], refusals[1], "the two backends refuse with one detail");
}

/// The server's request-header configuration with the default ceiling, as the switch alone gives it.
fn header_cfg(
    deny_identity: &[crate::http_verb::IdentityHeader],
    extra_ceiling: &[&str],
) -> crate::http_verb::HttpVerbsConfig {
    let v = crate::http_verb::EnvValues { handlers: Some("on"), ..Default::default() };
    let mut cfg = crate::http_verb::config_from_values(&v).expect("config").expect("the switch is on");
    Arc::make_mut(&mut cfg.ceiling).extend(extra_ceiling.iter().map(|s| s.to_string()));
    cfg.deny = Arc::new(crate::http_verb::fixed_deny(deny_identity));
    cfg
}

/// A stored record naming a denied field is refused `501` by the parent before any worker runs (the stub worker
/// would answer something else), on both backends, and the detail names neither the field nor its value
/// (ADR-0161 D12, D13).
#[test]
fn a_stored_cookie_is_501_from_the_parent_under_isolation() {
    for be in backends() {
        let r = if be == Be::Proc { Rig::stubbed(&json!({})) } else { Rig::new(be, "conditional") };
        let w = world(&r, Some(HttpDecl { request_headers: vec!["cookie".into()], ..decl() }), &[]);
        let mut raw = axum::http::HeaderMap::new();
        raw.insert("cookie", "session=s3cr3t".parse().unwrap());
        let e = entry("POST").with_request(&raw, &header_cfg(&[], &[]));
        let err = r
            .exec
            .invoke_http(&w.route, None, &who("alice"), serde_json::to_vec(&[body("x")]).unwrap(), e)
            .expect_err("refused");
        let (status, code, detail, _) = served(err);
        assert_eq!((status, code.as_str()), (501, "unsupported-feature"), "[{be:?}] {detail}");
        assert!(!detail.to_ascii_lowercase().contains("cookie") && !detail.contains("s3cr3t"), "[{be:?}] {detail}");
    }
}

/// The same for the OIDC token header: the deny holds it, so a record naming it never reaches a worker with the token.
#[test]
fn a_stored_oidc_token_header_is_501_from_the_parent_under_isolation() {
    for be in backends() {
        let r = if be == Be::Proc { Rig::stubbed(&json!({})) } else { Rig::new(be, "conditional") };
        let w = world(&r, Some(HttpDecl { request_headers: vec!["x-id-token".into()], ..decl() }), &[]);
        let mut raw = axum::http::HeaderMap::new();
        raw.insert("x-id-token", "eyJ.tok.en".parse().unwrap());
        let idh = [crate::http_verb::IdentityHeader { name: "X-Id-Token".into(), source: "RESTACT_OIDC_JWT_HEADER" }];
        let e = entry("POST").with_request(&raw, &header_cfg(&idh, &["x-id-token"]));
        let err = r
            .exec
            .invoke_http(&w.route, None, &who("alice"), serde_json::to_vec(&[body("x")]).unwrap(), e)
            .expect_err("refused");
        let (status, code, detail, _) = served(err);
        assert_eq!((status, code.as_str()), (501, "unsupported-feature"), "[{be:?}] {detail}");
        assert!(!detail.to_ascii_lowercase().contains("x-id-token") && !detail.contains("eyJ"), "[{be:?}] {detail}");
    }
}

/// The declared fields are selected only for a caller the verb's execute policy admits, on both backends: a
/// caller the policy refuses is answered `403` or `401` and learns nothing of what the verb declares, neither
/// from a `501` for a name the ceiling dropped nor from a `400` for a malformed value. The owner, sent the same
/// request, gets the `501` and the `400`, so the refusals are reachable. Kills: extraction that ignores the
/// execute decision, in either backend.
#[test]
fn a_refused_caller_learns_no_declaration_from_a_501_or_a_400_on_both_backends() {
    let anon = Principal::default();
    for be in backends() {
        let r = Rig::new(be, "conditional");
        let call = |route: &str, who: &Principal, raw: &axum::http::HeaderMap| {
            let e = entry("POST").with_request(raw, &header_cfg(&[], &["x-github-event"]));
            r.exec.invoke_http(route, None, who, serde_json::to_vec(&[body("x")]).unwrap(), e)
        };
        // A name the ceiling does not hold.
        let w = world(&r, Some(HttpDecl { request_headers: vec!["x-custom".into()], ..decl() }), &[]);
        let mut raw = axum::http::HeaderMap::new();
        raw.insert("x-custom", "v".parse().unwrap());
        let (st, code, _, _) = served(call(&w.route, &who("alice"), &raw).expect_err("the owner is refused the name"));
        assert_eq!((st, code.as_str()), (501, "unsupported-feature"), "[{be:?}] owner control");
        for (label, p) in [("bob", who("bob")), ("anonymous", anon.clone())] {
            let (st, code, detail, _) = served(call(&w.route, &p, &raw).expect_err("refused"));
            assert!(st == 401 || st == 403, "[{be:?}] {label}: {st} {code} {detail}");
            assert!(!detail.to_ascii_lowercase().contains("x-custom"), "[{be:?}] {label}: {detail}");
        }
        // A value outside visible ASCII on a field the ceiling holds.
        let w = world(&r, Some(HttpDecl { request_headers: vec!["x-github-event".into()], ..decl() }), &[]);
        let mut raw = axum::http::HeaderMap::new();
        raw.insert("x-github-event", axum::http::HeaderValue::from_bytes(b"a\x80b").unwrap());
        let (st, _, _, _) = served(call(&w.route, &who("alice"), &raw).expect_err("the owner's malformed value"));
        assert_eq!(st, 400, "[{be:?}] owner control");
        let (st, code, detail, _) = served(call(&w.route, &who("bob"), &raw).expect_err("refused"));
        assert_eq!(st, 403, "[{be:?}] bob: {code} {detail}");
    }
}

/// An over-quota caller who sends a malformed declared field is answered `429`, as in process: the quota check
/// runs before the extraction's `400`. The stub rig's call cap is one, spent by the first call.
/// Kills: extraction answered ahead of the parent's quota check.
#[test]
fn an_over_quota_caller_gets_429_before_a_400_under_isolation() {
    let r = Rig::stubbed(&json!({}));
    let w = world(&r, Some(HttpDecl { request_headers: vec!["x-github-event".into()], ..decl() }), &[]);
    let cfg = header_cfg(&[], &["x-github-event"]);
    let send = |v: &[u8]| {
        let mut raw = axum::http::HeaderMap::new();
        raw.insert("x-github-event", axum::http::HeaderValue::from_bytes(v).unwrap());
        r.exec.invoke_http(
            &w.route,
            None,
            &who("alice"),
            serde_json::to_vec(&[body("x")]).unwrap(),
            entry("POST").with_request(&raw, &cfg),
        )
    };
    let _ = send(b"push");
    let (st, code, detail, _) = served(send(b"a\x80b").expect_err("refused"));
    assert_eq!((st, code.as_str()), (429, "quota"), "{detail}");
}

/// The parent hands a worker only the query pairs the pinned record declares, and only to a caller its execute
/// policy admits on a matching kind; a worker never holds a name the verb did not declare, so a guest can never
/// show a regression here. A refused or undeclared name is not in the serialised hand-over either.
/// Kills: a hand-over that carries the raw query, or selects it before the execute and kind gates.
#[test]
fn the_worker_is_handed_only_the_declared_query_pairs() {
    use crate::http_verb::frame::HttpEntry;
    use crate::process_exec::HttpRun;
    use crate::query_params::ParsedQuery;
    let r = Rig::new(Be::InProc, "conditional");
    let wasm = r.wasm.clone().expect("in-process executor");
    let q = Arc::new(ParsedQuery::parse("tag=a&zz=secret-b&tag=c"));
    let star = world(&r, Some(HttpDecl { request_query: vec!["tag".into()], request_query_any: true, ..decl() }), &[]);
    let strict = world(&r, Some(HttpDecl { request_query: vec!["tag".into()], ..decl() }), &[]);
    let wire = |route: &str, e: HttpEntry, required: Option<VerbKind>, p: &Principal| {
        let e = e.with_query(q.clone()).with_target("/act/a:b?tag=a&zz=secret-b&tag=c");
        let run = HttpRun::new(&wasm, route, &e, required, p).expect("a run");
        let json = serde_json::to_string(&run.wire).unwrap();
        assert!(!json.contains("zz") && !json.contains("secret-b"), "the raw query reached the hand-over: {json}");
        run.wire.query
    };
    let want = vec![("tag".to_string(), "a".to_string()), ("tag".to_string(), "c".to_string())];
    let none: Vec<(String, String)> = Vec::new();
    assert_eq!(wire(&star.route, entry("POST"), Some(VerbKind::Action), &who("alice")), want, "route, owner");
    assert_eq!(wire(&star.route, entry("POST"), None, &who("alice")), want, "route, any kind");
    assert_eq!(wire(&star.route, HttpEntry::accessor("PUT"), Some(VerbKind::Action), &who("alice")), want, "accessor");
    assert_eq!(wire(&star.route, entry("POST"), Some(VerbKind::Action), &who("bob")), none, "a caller refused execute");
    assert_eq!(wire(&star.route, entry("POST"), Some(VerbKind::Function), &who("alice")), none, "a kind mismatch");
    assert_eq!(
        wire(&strict.route, entry("POST"), Some(VerbKind::Action), &who("alice")),
        none,
        "a refused route query"
    );
    assert_eq!(
        wire(&strict.route, HttpEntry::accessor("PUT"), Some(VerbKind::Action), &who("alice")),
        none,
        "a refused accessor query"
    );
}

mod ephemeral;
mod webhook_account;

/// A policy that names each of two `readers:` objects in several entries costs the parent one read of each
/// per request, with the same answers on both backends (ADR-0108 D7). The parent's checks are the root
/// pre-check and, under isolation, the gate that selects the declared header fields; the worker reads its
/// own store handle, which the parent's fault store does not count.
#[test]
fn repeated_readers_entries_cost_the_parent_one_read_per_path_per_request() {
    for be in backends() {
        let r = Rig::tuned(be, "conditional", &Tune { fault: true, ..Tune::default() });
        let w = world(&r, Some(decl()), &[]);
        let alice = who("alice");
        let (ws1, ws2) = ("irw/ws1", "irw/ws2");
        for (path, read) in [(ws1, r#"["owner","sub:bob"]"#), (ws2, r#"["owner"]"#)] {
            let mut a = Attrs::new();
            a.insert("n".into(), json!("1"));
            a.insert("$policy".into(), json!(format!(r#"{{"read":{read},"write":["owner"],"delete":["owner"]}}"#)));
            r.exec.object_put(path, &alice, a, None).unwrap_or_else(|e| panic!("seed {path}: {e:?}"));
        }
        let mut execute: Vec<String> = Vec::new();
        for _ in 0..3 {
            execute.extend([ws1, ws2].map(|p| format!("readers:{p}")));
        }
        r.put_record(&w.route, "action", &r.sha, &ALL_IMPORTS, Some(&decl()), &[], json!({"execute": execute}));
        let fault = r.fault.clone().expect("fault store");

        for (who_, want) in [("bob", 200u16), ("carol", 403), ("bob", 200)] {
            let before = fault.get_attrs_log().len();
            let got = crate::request::with_request(edge_ctx(&[]), || {
                r.exec.invoke_http(&w.route, None, &who(who_), serde_json::to_vec(&[body("x")]).unwrap(), entry("POST"))
            });
            let status = match got {
                Ok(o) => o.status,
                Err(e) => served(e).0,
            };
            assert_eq!(status, want, "[{be:?}] {who_}");
            let log = fault.get_attrs_log()[before..].to_vec();
            for p in [ws1, ws2] {
                let n = log.iter().filter(|l| l.as_str() == p).count();
                assert!(n <= 1, "[{be:?}] {who_}: the parent read {p} {n} times in one request: {log:?}");
            }
            assert!(log.iter().any(|l| l == ws1), "[{be:?}] {who_}: the counter did not see the walk: {log:?}");
        }
    }
}

/// The worker's reply flag comes from the request context it runs the invocation in, and an HTTP frame
/// runs in a context of its own: a commit fault must still reach the flag (ADR-0161 D21).
/// Kills: a worker whose HTTP arm reports `unknown_outcome` false after the commit faulted.
#[test]
fn a_commit_fault_in_an_http_frame_reaches_the_workers_unknown_outcome_flag() {
    let r = Rig::tuned(Be::InProc, "atomic-invocation", &Tune { fault: true, ..Tune::default() });
    let w = world(&r, Some(decl()), &[]);
    let fault = r.fault.clone().expect("fault store");
    fault.fail_put_attrs(&w.bound);
    let wasm = r.wasm.clone().expect("in-process executor");
    let (out, flagged) = crate::worker::run_in_request_context(|| {
        wasm.invoke_metered_http(
            &w.route,
            None,
            &who("alice"),
            serde_json::to_vec(&[set("v1")]).unwrap(),
            &entry("POST"),
            Vec::new(),
        )
    });
    assert!(fault.injected() > 0, "the commit's write must have hit the fault");
    assert!(out.0.is_err(), "a faulted commit fails the invocation");
    assert!(flagged, "the worker's reply must report the outcome unknown");
}
