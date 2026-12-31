//! A deployment record whose code cannot be read is still indexed, as a fenced entry (#1769).
//!
//! A worker (or a restarting server) that skips such a record also drops the record's declared data
//! properties, so every `read: owner` / `write: owner` / `final` declaration on it stops applying. The record
//! is therefore kept: its declarations, policy and rank still apply, and invoking it answers 503
//! `unavailable` (with `Retry-After: 1` when the blob read ERRORED, without one when the blob is MISSING).
//!
//! The rig seeds one store through a healthy server executor, arms a [`FaultStore`] over it, and builds a
//! fresh executor (`Worker` role, as an isolation worker restores, and `Server` role, as a restart does).
//! Every reader of the declarations is one test, on each store backend, for a missing blob and for a read
//! error. Process isolation is driven by `scripts/verb-contract-test.sh` and the PostgreSQL worker cells in
//! `pg/fenced_record_tests.rs`.
//!
//! Not testable here: an event payload carries no declared property value (only the writer's subject), so
//! there is no declaration-dependent event field to pin.
//!
//! One filter selects the file: `cargo test -p restactd --lib fenced_record_tests`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::store::Store;
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{backends, backends_own_db, token, uniq};
use crate::wasm_exec::{StoreRole, WasmtimeExecutor};

const PROBE_REL: &str = "../examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm";
const WC_REL: &str = "../examples/word-count/target/wasm32-wasip1/release/word_count.wasm";
const JS_REL: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";
const PY_REL: &str = "../examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm";
const SECRET_VALUE: &str = "S3CRET-1769";
const OPEN_POLICY: &str = r#"{"read":["public"],"write":["public"],"delete":["owner"]}"#;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Fault {
    /// `get_blob` answers "no such blob".
    Missing,
    /// `get_blob` errors (a transient read failure).
    ReadError,
}

const FAULTS: [Fault; 2] = [Fault::Missing, Fault::ReadError];
const ROLES: [StoreRole; 3] = [StoreRole::Worker, StoreRole::Server, StoreRole::IsolationWorker];
/// The management cells: an isolation worker fences at invoke, so its restore holds no fence to heal.
const ROLES_MGMT: [StoreRole; 2] = [StoreRole::Worker, StoreRole::Server];

fn art(rel: &str, what: &str, kind: crate::tests::require_artifact::Artifact) -> Option<Vec<u8>> {
    let b = std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(rel)).ok();
    if b.is_none() {
        crate::tests::require_artifact::missing(kind, what);
    }
    b
}

struct Bytes {
    probe: Vec<u8>,
    wc: Vec<u8>,
}

fn bytes() -> Option<Bytes> {
    use crate::tests::require_artifact::Artifact::Demo;
    Some(Bytes { probe: art(PROBE_REL, "obj_probe.wasm", Demo)?, wc: art(WC_REL, "word_count.wasm", Demo)? })
}

fn executor(store: Arc<dyn Store>, role: StoreRole) -> Result<Arc<WasmtimeExecutor>, String> {
    let coord: Arc<dyn crate::coordinator::Coordinator> =
        Arc::new(crate::coordinator::InProcessCoordinator::new(store.clone()).expect("coordinator"));
    WasmtimeExecutor::with_backends(store, coord, Arc::new(crate::quota::Quotas::from_env()), role)
        .map(Arc::new)
        .map_err(|e| e.to_string())
}

fn state(exec: Arc<WasmtimeExecutor>, store: Arc<dyn Store>) -> Arc<AppState> {
    let st =
        crate::tests::http_tests::mk_state(exec, Some(crate::tests::grants_tests::SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    Arc::new(st)
}

fn state_spanning(
    exec: Arc<WasmtimeExecutor>,
    store: Arc<dyn Store>,
    coord: Arc<dyn crate::coordinator::Coordinator>,
) -> Arc<AppState> {
    let st =
        crate::tests::http_tests::mk_state(exec, Some(crate::tests::grants_tests::SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    st.coordinator = coord;
    Arc::new(st)
}

struct R {
    status: StatusCode,
    retry_after: Option<String>,
    text: String,
}

async fn call(
    st: &Arc<AppState>,
    method: &str,
    path: &str,
    who: Option<&str>,
    ctype: Option<&str>,
    body: Vec<u8>,
) -> R {
    let mut b = Request::builder().method(method).uri(path);
    if let Some(t) = who {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    if let Some(c) = ctype {
        b = b.header(header::CONTENT_TYPE, c);
    }
    let resp =
        crate::grants::test_router(st).oneshot(b.body(Body::from(body)).expect("request")).await.expect("response");
    let status = resp.status();
    let retry_after = resp.headers().get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()).map(String::from);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    R { status, retry_after, text: String::from_utf8_lossy(&bytes).to_string() }
}

/// The seeded world: `root` holds alice's object and her word-count verb that declares its properties.
struct World {
    store: Arc<dyn Store>,
    fault: Arc<FaultStore>,
    alice: String,
    bob: String,
    root: String,
    wc: Vec<u8>,
    probe: Vec<u8>,
}

impl World {
    /// Seed `store` through a healthy server executor.
    async fn seed(store: Arc<dyn Store>, b: &Bytes) -> World {
        let tag: String = uniq("fr").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase();
        let fault = FaultStore::new(store.clone());
        let w = World {
            store: store.clone(),
            fault,
            alice: token(&uniq("alice")),
            bob: token(&uniq("bob")),
            root: format!("fr{tag}"),
            wc: b.wc.clone(),
            probe: b.probe.clone(),
        };
        let st = state(executor(store.clone(), StoreRole::Server).expect("server executor"), store);
        let r = &w.root;
        w.deploy(&st, &w.alice, &format!("{r}/{{id}}:open"), &w.wc, "").await;
        w.deploy(&st, &w.bob, &format!("{r}p/{{id}}:probe"), &w.probe, "&object=allow").await;
        w.deploy(&st, &w.bob, &format!("{r}/{{id}}:peek"), &w.probe, "&object=allow").await;
        w.declare(&st, &format!("{r}/{{id}}:open")).await;
        let body = format!(r#"{{"secret":"{SECRET_VALUE}","note":"open","sealed":"orig","$policy":{OPEN_POLICY}}}"#);
        let put =
            call(&st, "PUT", &format!("/act/{r}/1"), Some(&w.alice), Some("application/json"), body.into_bytes()).await;
        assert!(put.status.is_success(), "seed the object: {} {}", put.status, put.text);
        w
    }

    async fn deploy(&self, st: &Arc<AppState>, who: &str, route: &str, bytes: &[u8], extra: &str) {
        let r = call(
            st,
            "POST",
            &format!("/act/modules?verb={route}&kind=action&exec=public&wall_ms=30000{extra}"),
            Some(who),
            Some("application/wasm"),
            bytes.to_vec(),
        )
        .await;
        assert_eq!(r.status, StatusCode::CREATED, "deploy {route}: {}", r.text);
    }

    /// `secret` is owner-only; `sealed` is final.
    async fn declare(&self, st: &Arc<AppState>, route: &str) {
        self.declare_secret(st, route, "owner").await;
    }

    /// As [`declare`](Self::declare), with `secret` readable by `reader`.
    async fn declare_secret(&self, st: &Arc<AppState>, route: &str, reader: &str) {
        let props = format!(
            r#"{{"dataProperties":[{{"name":"secret","acl":{{"read":["{reader}"],"write":["owner"]}}}},{{"name":"sealed","final":true,"acl":{{"read":["public"],"write":["public"]}}}}]}}"#
        );
        let r = call(
            st,
            "PUT",
            &format!("/act/{route}/props"),
            Some(&self.alice),
            Some("application/json"),
            props.into_bytes(),
        )
        .await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "declare properties on {route}: {}", r.text);
    }

    fn sha_of(&self, route: &str) -> String {
        self.store
            .deployments()
            .expect("deployments")
            .into_iter()
            .find(|r| r.route == route)
            .unwrap_or_else(|| panic!("no record {route}"))
            .sha256
    }

    fn arm(&self, route: &str, fault: Fault) {
        let sha = self.sha_of(route);
        match fault {
            Fault::Missing => self.fault.hide_blob(&sha),
            Fault::ReadError => self.fault.fail_get_blob(&sha),
        }
    }

    /// A fresh executor over the faulted store, as an isolation worker or a restarted server builds one.
    fn fresh(&self, role: StoreRole) -> (Arc<WasmtimeExecutor>, Arc<AppState>) {
        let fs: Arc<dyn Store> = self.fault.clone();
        let exec =
            executor(fs.clone(), role).unwrap_or_else(|e| panic!("{role:?} executor over the faulted store: {e}"));
        let st = state(exec.clone(), fs);
        (exec, st)
    }

    /// [`fresh`](Self::fresh) on a store that spans nodes, as PostgreSQL does: the management writes take the
    /// cluster-lock path and re-read the stored record first.
    fn fresh_spanning(&self, role: StoreRole) -> (Arc<WasmtimeExecutor>, Arc<AppState>) {
        let fs: Arc<dyn Store> = self.fault.clone();
        let coord: Arc<dyn crate::coordinator::Coordinator> =
            Arc::new(crate::tests::multi_node_mem_tests::SpanningCoord(
                crate::coordinator::InProcessCoordinator::new(fs.clone()).expect("coordinator"),
            ));
        let exec = Arc::new(
            WasmtimeExecutor::with_backends(
                fs.clone(),
                coord.clone(),
                Arc::new(crate::quota::Quotas::from_env()),
                role,
            )
            .unwrap_or_else(|e| panic!("{role:?} executor: {e}")),
        );
        let st = state_spanning(exec.clone(), fs, coord);
        (exec, st)
    }

    fn obj(&self) -> String {
        format!("/act/{}/1", self.root)
    }

    /// A probe command as bob.
    async fn probe(&self, st: &Arc<AppState>, cmd: &str) -> R {
        call(st, "POST", &format!("/act/{}p/1:probe", self.root), Some(&self.bob), None, cmd.as_bytes().to_vec()).await
    }
}

fn names_secret(t: &str) -> bool {
    t.contains(SECRET_VALUE)
}

/// Every cell runs on each store backend, for each fault, on each role.
macro_rules! each {
    ($b:ident, $w:ident, $fault:ident, $role:ident, $st:ident, $label:ident, $body:block) => {
        let Some($b) = bytes() else { return };
        for backend in backends() {
            for $fault in FAULTS {
                for $role in ROLES {
                    let $w = World::seed(backend.store.clone(), &$b).await;
                    $w.arm(&format!("{}/{{id}}:open", $w.root), $fault);
                    let (_exec, $st) = $w.fresh($role);
                    let $label = format!("[{} {:?} {:?}]", backend.name, $fault, $role);
                    $body
                }
            }
        }
    };
}

// ---- 1: the data plane ----------------------------------------------------------------------

async fn fenced_anonymous_get_hides_an_owner_only_property() {
    each!(b, w, fault, role, st, label, {
        let r = call(&st, "GET", &w.obj(), None, None, Vec::new()).await;
        assert_eq!(r.status, StatusCode::OK, "{label} control: the object is readable: {}", r.text);
        assert!(r.text.contains("open"), "{label} control: a public member is served: {}", r.text);
        assert!(!names_secret(&r.text), "{label} an anonymous GET served a declared owner-only property: {}", r.text);
        let r = call(&st, "GET", &w.obj(), Some(&w.bob), None, Vec::new()).await;
        assert!(!names_secret(&r.text), "{label} another principal's GET served it: {}", r.text);
        let r = call(&st, "GET", &w.obj(), Some(&w.alice), None, Vec::new()).await;
        assert!(names_secret(&r.text), "{label} control: the owner still reads it: {}", r.text);
    });
}

// ---- 2: another owner's verb, get-at and get -------------------------------------------------

async fn fenced_another_owners_verb_cannot_read_the_property() {
    each!(b, w, fault, role, st, label, {
        let r = w.probe(&st, &format!("getat {}/1 secret", w.root)).await;
        assert_eq!(r.status, StatusCode::OK, "{label} control: the indexed probe runs: {}", r.text);
        assert_eq!(r.text, "<none>", "{label} get-at returned a declared owner-only property");
        let r = call(&st, "POST", &format!("/act/{}/1:peek", w.root), Some(&w.bob), None, b"get secret".to_vec()).await;
        assert_eq!(r.status, StatusCode::OK, "{label} control: the indexed bound verb runs: {}", r.text);
        assert_eq!(r.text, "<none>", "{label} a bound get returned it");
        let r = w.probe(&st, &format!("getat {}/1 note", w.root)).await;
        assert_eq!(r.text, "open", "{label} control: a public member is still readable by the verb");
    });
}

// ---- 3: query and listing --------------------------------------------------------------------

async fn fenced_query_and_listing_do_not_expose_the_property() {
    each!(b, w, fault, role, st, label, {
        let r = w.probe(&st, &format!("qry {}/ secret 0 10", w.root)).await;
        assert_eq!(r.status, StatusCode::OK, "{label} control: obj.query runs: {}", r.text);
        assert!(r.text.contains(&format!("{}/1", w.root)), "{label} control: the object is listed: {}", r.text);
        assert!(
            !names_secret(&r.text),
            "{label} obj.query projected or ordered by a declared owner-only property: {}",
            r.text
        );
        let l = call(&st, "GET", &format!("/act?prefix={}/", w.root), Some(&w.bob), None, Vec::new()).await;
        assert!(l.text.contains(&format!("{}/1", w.root)), "{label} control: the listing names the object: {}", l.text);
        assert!(!names_secret(&l.text), "{label} the listing carried it: {}", l.text);
        let f = call(
            &st,
            "GET",
            &format!("/act?prefix={}/&filter=secret%3D{SECRET_VALUE}", w.root),
            Some(&w.bob),
            None,
            Vec::new(),
        )
        .await;
        assert!(
            !f.text.contains(&format!("{}/1", w.root)),
            "{label} a filter on a declared owner-only property matched for another principal: {}",
            f.text
        );
        let m = call(&st, "GET", &format!("/act?prefix={}/&read_mask=secret", w.root), Some(&w.bob), None, Vec::new())
            .await;
        assert!(!names_secret(&m.text), "{label} a projection exposed it: {}", m.text);
        let fo = call(
            &st,
            "GET",
            &format!("/act?prefix={}/&filter=secret%3D{SECRET_VALUE}", w.root),
            Some(&w.alice),
            None,
            Vec::new(),
        )
        .await;
        assert!(fo.text.contains(&format!("{}/1", w.root)), "{label} control: the owner's filter matches: {}", fo.text);
    });
}

// ---- 5: shape --------------------------------------------------------------------------------

async fn fenced_shape_does_not_name_the_property() {
    each!(b, w, fault, role, st, label, {
        let r = w.probe(&st, &format!("shapeat {}/1", w.root)).await;
        assert_eq!(r.status, StatusCode::OK, "{label} control: shape-at runs: {}", r.text);
        assert!(r.text.contains("note"), "{label} control: a public property is named: {}", r.text);
        assert!(!r.text.contains("secret"), "{label} shape-at named a declared owner-only property: {}", r.text);
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fenced_anonymous_hides_owners_listing_name_cases() {
    crate::tests::test_support::run_async_cases!(
        fenced_anonymous_get_hides_an_owner_only_property,
        fenced_another_owners_verb_cannot_read_the_property,
        fenced_query_and_listing_do_not_expose_the_property,
        fenced_shape_does_not_name_the_property,
    );
}

// ---- 6: writes and final ---------------------------------------------------------------------

async fn fenced_declared_writes_and_final_still_refuse_a_non_owner() {
    each!(b, w, fault, role, st, label, {
        let r = call(&st, "PUT", &w.obj(), Some(&w.bob), Some("application/json"), br#"{"secret":"hacked"}"#.to_vec())
            .await;
        assert!(!r.status.is_success(), "{label} a non-owner wrote an owner-only property: {} {}", r.status, r.text);
        let r = w.probe(&st, &format!("setat {}/1 secret hacked", w.root)).await;
        assert_ne!(r.text, "ok", "{label} a verb of another owner wrote it");
        let r = call(&st, "PUT", &w.obj(), Some(&w.bob), Some("application/json"), br#"{"sealed":"changed"}"#.to_vec())
            .await;
        assert!(!r.status.is_success(), "{label} a final property was written twice: {} {}", r.status, r.text);
        let stored = w.store.get_attrs(&format!("{}/1", w.root)).unwrap_or_default();
        assert_eq!(
            stored.get("secret").and_then(|v| v.as_str()),
            Some(SECRET_VALUE),
            "{label} the stored secret changed"
        );
        assert_eq!(stored.get("sealed").and_then(|v| v.as_str()), Some("orig"), "{label} the final property changed");
        let ok =
            call(&st, "PUT", &w.obj(), Some(&w.alice), Some("application/json"), br#"{"secret":"rotated"}"#.to_vec())
                .await;
        assert!(ok.status.is_success(), "{label} control: the owner may write it: {} {}", ok.status, ok.text);
    });
}

// ---- the verb itself: 503 ---------------------------------------------------------------------

async fn fenced_verb_answers_unavailable_and_indexed_routes_still_run() {
    each!(b, w, fault, role, st, label, {
        let r = call(&st, "POST", &format!("/act/{}/1:open", w.root), Some(&w.bob), None, b"a b c".to_vec()).await;
        assert_eq!(
            r.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{label} a verb whose code cannot be read answers 503, not 404 or Superseded: {}",
            r.text
        );
        assert!(r.text.contains("unavailable"), "{label} the code is `unavailable`: {}", r.text);
        match fault {
            Fault::ReadError => {
                assert_eq!(r.retry_after.as_deref(), Some("1"), "{label} a transient read error is retryable")
            }
            Fault::Missing => {
                assert_eq!(r.retry_after, None, "{label} a missing blob needs an operator, no retry hint")
            }
        }
        let ok = w.probe(&st, "get nothing").await;
        assert_eq!(
            ok.status,
            StatusCode::OK,
            "{label} an indexed route runs while another record is fenced: {}",
            ok.text
        );
    });
}

// ---- a property write on a fenced verb is refused whole ---------------------------------------

async fn a_property_write_on_a_fenced_verb_is_refused_and_stores_nothing() {
    each!(b, w, fault, role, st, label, {
        let route = format!("{}/{{id}}:open", w.root);
        let before = serde_json::to_value(w.store.deployment(&route).unwrap().expect("record")).unwrap();
        let props = r#"{"dataProperties":[{"name":"secret","acl":{"read":["public"],"write":["public"]}}]}"#;
        let r = call(
            &st,
            "PUT",
            &format!("/act/{route}/props"),
            Some(&w.alice),
            Some("application/json"),
            props.as_bytes().to_vec(),
        )
        .await;
        assert_eq!(
            r.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{label} the owner learns the code is unreadable: {} {}",
            r.status,
            r.text
        );
        let after = serde_json::to_value(w.store.deployment(&route).unwrap().expect("record")).unwrap();
        assert_eq!(before, after, "{label} a refused property write changed the stored record");
        let g = call(&st, "GET", &w.obj(), Some(&w.bob), None, Vec::new()).await;
        assert!(!names_secret(&g.text), "{label} the refused write loosened the declaration: {}", g.text);
    });
}

// ---- 8: shadowing ----------------------------------------------------------------------------

async fn fenced_record_still_shadows_a_less_specific_verb() {
    let Some(b) = bytes() else { return };
    for backend in backends() {
        for fault in FAULTS {
            for role in ROLES {
                let w = World::seed(backend.store.clone(), &b).await;
                let seed = state(executor(backend.store.clone(), StoreRole::Server).unwrap(), backend.store.clone());
                let specific = format!("{}s/1:go", w.root);
                let general = format!("{}s/{{id}}:go", w.root);
                w.deploy(&seed, &w.alice, &specific, &w.wc, "").await;
                w.deploy(&seed, &w.alice, &general, &w.probe, "&object=allow").await;
                w.arm(&specific, fault);
                let (_e, st) = w.fresh(role);
                let label = format!("[{} {fault:?} {role:?}]", backend.name);
                let r =
                    call(&st, "POST", &format!("/act/{}s/1:go", w.root), Some(&w.bob), None, b"get x".to_vec()).await;
                assert_eq!(
                    r.status,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "{label} the less specific verb ran in place of the fenced one: {} {}",
                    r.status,
                    r.text
                );
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fenced_declared_writes_answers_write_still_cases() {
    crate::tests::test_support::run_async_cases!(
        fenced_declared_writes_and_final_still_refuse_a_non_owner,
        fenced_verb_answers_unavailable_and_indexed_routes_still_run,
        a_property_write_on_a_fenced_verb_is_refused_and_stores_nothing,
        fenced_record_still_shadows_a_less_specific_verb,
    );
}

/// An accessor verb is the host's default for its key: a fenced `:get` still answers in its place.
async fn fenced_accessor_still_shadows_the_native_default() {
    let Some(b) = bytes() else { return };
    for backend in backends() {
        for fault in FAULTS {
            for role in ROLES {
                let w = World::seed(backend.store.clone(), &b).await;
                let seed = state(executor(backend.store.clone(), StoreRole::Server).unwrap(), backend.store.clone());
                let acc = format!("{}a/{{id}}:get", w.root);
                let up = call(
                    &seed,
                    "POST",
                    &format!("/act/modules?verb={acc}&kind=function&exec=public&wall_ms=30000"),
                    Some(&w.alice),
                    Some("application/wasm"),
                    w.wc.clone(),
                )
                .await;
                assert_eq!(up.status, StatusCode::CREATED, "deploy the accessor {acc}: {}", up.text);
                let put = call(
                    &seed,
                    "PUT",
                    &format!("/act/{}a/1", w.root),
                    Some(&w.alice),
                    Some("application/json"),
                    br#"{"k":"v"}"#.to_vec(),
                )
                .await;
                assert!(put.status.is_success(), "seed: {} {}", put.status, put.text);
                w.arm(&acc, fault);
                let (_e, st) = w.fresh(role);
                let label = format!("[{} {fault:?} {role:?}]", backend.name);
                let r = call(&st, "GET", &format!("/act/{}a/1", w.root), Some(&w.bob), None, Vec::new()).await;
                assert_eq!(
                    r.status,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "{label} the native GET ran in place of the fenced accessor: {} {}",
                    r.status,
                    r.text
                );
            }
        }
    }
}

// ---- 9: healing by the owner ------------------------------------------------------------------

fn enc_route(r: &str) -> String {
    r.replace('{', "%7B").replace('}', "%7D")
}

/// A non-owner is refused a redeploy and a delete over a fenced verb; its owner redeploys it (the fence lifts and
/// the declarations stand) and then deletes it.
async fn owner_heals(w: &World, st: &Arc<AppState>, label: &str) {
    let route = format!("{}/{{id}}:open", w.root);
    let q = format!("/act/modules?verb={route}&kind=action&exec=public&wall_ms=30000&object=allow");
    let nope = call(st, "POST", &q, Some(&w.bob), Some("application/wasm"), w.probe.clone()).await;
    assert!(
        nope.status == StatusCode::FORBIDDEN || nope.status == StatusCode::UNAUTHORIZED,
        "{label} a non-owner redeployed over a fenced verb: {} {}",
        nope.status,
        nope.text
    );
    let del_path = format!("/act/{}/code", enc_route(&route));
    let no_del = call(st, "DELETE", &del_path, Some(&w.bob), None, Vec::new()).await;
    assert!(
        !no_del.status.is_success(),
        "{label} a non-owner deleted a fenced verb: {} {}",
        no_del.status,
        no_del.text
    );
    let up = call(st, "POST", &q, Some(&w.alice), Some("application/wasm"), w.probe.clone()).await;
    assert_eq!(up.status, StatusCode::CREATED, "{label} the owner could not redeploy over a fenced verb: {}", up.text);
    let r = call(
        st,
        "POST",
        &format!("/act/{}/1:open", w.root),
        Some(&w.bob),
        None,
        format!("getat {}/1 secret", w.root).into_bytes(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{label} the redeployed verb runs: {}", r.text);
    assert_eq!(r.text, "<none>", "{label} the declarations survive the redeploy");
    // A closed rule keeps the verb while an object it covers is stored.
    w.declare_secret(st, &route, "public").await;
    let del = call(st, "DELETE", &del_path, Some(&w.alice), None, Vec::new()).await;
    assert!(del.status.is_success(), "{label} the owner could not delete the verb: {} {}", del.status, del.text);
    let gone = call(st, "POST", &format!("/act/{}/1:open", w.root), Some(&w.bob), None, b"x".to_vec()).await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND, "{label} a deleted verb is gone: {}", gone.text);
}

async fn fenced_verb_can_be_redeployed_and_deleted_only_by_its_owner() {
    each!(b, w, fault, role, st, label, {
        owner_heals(&w, &st, &label).await;
    });
}

/// The same on a store that spans nodes, where a management write re-reads the stored record under the cluster
/// lock before it decides.
async fn fenced_verb_can_be_healed_by_its_owner_on_a_store_that_spans_nodes() {
    let Some(b) = bytes() else { return };
    for backend in backends() {
        for fault in FAULTS {
            for role in ROLES_MGMT {
                let w = World::seed(backend.store.clone(), &b).await;
                w.arm(&format!("{}/{{id}}:open", w.root), fault);
                let (_e, st) = w.fresh_spanning(role);
                owner_heals(&w, &st, &format!("[{} {:?} {:?} spanning]", backend.name, fault, role)).await;
            }
        }
    }
}

/// A deleted fenced verb leaves no record behind on a store that spans nodes either.
async fn the_owner_can_delete_a_fenced_verb_on_a_store_that_spans_nodes() {
    let Some(b) = bytes() else { return };
    for backend in backends() {
        for fault in FAULTS {
            let w = World::seed(backend.store.clone(), &b).await;
            let route = format!("{}/{{id}}:open", w.root);
            let a = state(executor(w.store.clone(), StoreRole::Server).expect("node a"), w.store.clone());
            w.declare_secret(&a, &route, "public").await;
            w.arm(&route, fault);
            let (_e, st) = w.fresh_spanning(StoreRole::Server);
            let label = format!("[{} {fault:?} spanning]", backend.name);
            let del =
                call(&st, "DELETE", &format!("/act/{}/code", enc_route(&route)), Some(&w.alice), None, Vec::new())
                    .await;
            assert!(
                del.status.is_success(),
                "{label} the owner could not delete a fenced verb: {} {}",
                del.status,
                del.text
            );
            assert!(
                w.store.deployment(&route).unwrap().is_none(),
                "{label} the record is still stored after the delete"
            );
        }
    }
}

/// A node that keeps a fenced entry can hold older declarations than the store: the code delete judges the stored
/// record.
async fn the_code_delete_of_a_fenced_verb_judges_the_stored_declarations() {
    let Some(b) = bytes() else { return };
    for backend in backends() {
        for fault in FAULTS {
            let w = World::seed(backend.store.clone(), &b).await;
            let route = format!("{}/{{id}}:open", w.root);
            let a = state(executor(w.store.clone(), StoreRole::Server).expect("node a"), w.store.clone());
            w.declare_secret(&a, &route, "public").await;
            w.arm(&route, fault);
            let (_e, st) = w.fresh_spanning(StoreRole::Server);
            w.declare(&a, &route).await;
            let label = format!("[{} {fault:?} spanning]", backend.name);
            let del_path = format!("/act/{}/code", enc_route(&route));
            let del = call(&st, "DELETE", &del_path, Some(&w.alice), None, Vec::new()).await;
            assert_eq!(del.status, StatusCode::CONFLICT, "{label} the closed rule was not kept: {}", del.text);
            assert!(w.store.deployment(&route).unwrap().is_some(), "{label} a refused delete removed the record");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fenced_accessor_still_redeployed_healed_delete_cases() {
    crate::tests::test_support::run_async_cases!(
        fenced_accessor_still_shadows_the_native_default,
        fenced_verb_can_be_redeployed_and_deleted_only_by_its_owner,
        fenced_verb_can_be_healed_by_its_owner_on_a_store_that_spans_nodes,
        the_owner_can_delete_a_fenced_verb_on_a_store_that_spans_nodes,
        the_code_delete_of_a_fenced_verb_judges_the_stored_declarations,
    );
}

// ---- 10: the fence lifts ---------------------------------------------------------------------

async fn fenced_verb_runs_again_after_the_store_heals_and_the_node_reloads() {
    let Some(b) = bytes() else { return };
    for backend in backends() {
        for fault in FAULTS {
            for role in ROLES_MGMT {
                let w = World::seed(backend.store.clone(), &b).await;
                w.arm(&format!("{}/{{id}}:open", w.root), fault);
                let (exec, st) = w.fresh(role);
                let label = format!("[{} {fault:?} {role:?}]", backend.name);
                let fenced =
                    call(&st, "POST", &format!("/act/{}/1:open", w.root), Some(&w.bob), None, b"a b".to_vec()).await;
                assert_eq!(
                    fenced.status,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "{label} fenced before the heal: {}",
                    fenced.text
                );
                if matches!(fault, Fault::ReadError) {
                    let body: serde_json::Value = serde_json::from_str(&fenced.text).expect("problem body");
                    assert_eq!(body["detail"], CODE_UNREAD, "{label} a fenced verb names its own code");
                }
                w.fault.heal();
                crate::executors::Executor::reload_all(exec.as_ref());
                let r =
                    call(&st, "POST", &format!("/act/{}/1:open", w.root), Some(&w.bob), None, b"a b".to_vec()).await;
                assert_eq!(
                    r.status,
                    StatusCode::OK,
                    "{label} the fence lifts on the next reload: {} {}",
                    r.status,
                    r.text
                );
                let g = call(&st, "GET", &w.obj(), Some(&w.bob), None, Vec::new()).await;
                assert!(!names_secret(&g.text), "{label} the declarations apply after the lift: {}", g.text);
            }
        }
    }
}

// ---- 11: the whole list fails ----------------------------------------------------------------

const LIST_UNREAD: &str = "the list of deployed verbs could not be read; retry";
const CODE_UNREAD: &str = "the verb's stored code could not be read; retry";

/// A refusal over an unreadable deployment list names the list, not a verb's code, and is retryable.
fn assert_list_unread(what: &str, r: &R) {
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{what}: {}", r.text);
    assert_eq!(r.retry_after.as_deref(), Some("1"), "{what}: the refusal says to retry");
    let body: serde_json::Value = serde_json::from_str(&r.text).unwrap_or_else(|e| panic!("{what}: {e}: {}", r.text));
    assert_eq!(body["restact_code"], "unavailable", "{what}: {}", r.text);
    assert_eq!(body["detail"], LIST_UNREAD, "{what}: {}", r.text);
}

async fn a_worker_that_cannot_list_deployments_answers_busy_to_every_request() {
    let Some(b) = bytes() else { return };
    for backend in backends() {
        let w = World::seed(backend.store.clone(), &b).await;
        w.fault.fail_deployments();
        let (_e, st) = w.fresh(StoreRole::Worker);
        assert!(w.fault.injected() >= 1, "[{}] the fault fired while the worker restored", backend.name);
        for (what, r) in [
            ("an indexed verb", w.probe(&st, "get x").await),
            ("the data plane", call(&st, "GET", &w.obj(), None, None, Vec::new()).await),
        ] {
            assert_eq!(
                r.status,
                StatusCode::SERVICE_UNAVAILABLE,
                "[{}] {what} on a worker with no deployment list must answer 503: {} {}",
                backend.name,
                r.status,
                r.text
            );
            assert_list_unread(&format!("[{}] {what} on a worker", backend.name), &r);
        }
    }
}

#[test]
fn a_server_that_cannot_list_deployments_refuses_to_start() {
    let Some(b) = bytes() else { return };
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    for backend in backends() {
        let w = rt.block_on(World::seed(backend.store.clone(), &b));
        w.fault.fail_deployments();
        let fs: Arc<dyn Store> = w.fault.clone();
        let r = executor(fs, StoreRole::Server);
        assert!(w.fault.injected() >= 1, "[{}] the fault fired", backend.name);
        match r {
            Ok(_) => panic!("[{}] a server booted on an empty registry after the deployment list failed", backend.name),
            Err(e) => assert!(e.contains("deployments"), "[{}] the refusal names the store read: {e}", backend.name),
        }
    }
}

// ---- 12: the reload tick keeps what it has ---------------------------------------------------

async fn a_reload_on_a_transient_read_error_keeps_the_registry() {
    let Some(b) = bytes() else { return };
    for backend in backends() {
        let w = World::seed(backend.store.clone(), &b).await;
        let (exec, st) = w.fresh(StoreRole::Server);
        let label = backend.name;
        let ok = call(&st, "POST", &format!("/act/{}/1:open", w.root), Some(&w.bob), None, b"a b".to_vec()).await;
        assert_eq!(ok.status, StatusCode::OK, "[{label}] control: the verb runs before the fault: {}", ok.text);
        w.fault.fail_deployments();
        crate::executors::Executor::reload_all(exec.as_ref());
        assert!(w.fault.injected() >= 1, "[{label}] the reload read the list");
        let r = call(&st, "POST", &format!("/act/{}/1:open", w.root), Some(&w.bob), None, b"a b".to_vec()).await;
        assert_eq!(r.status, StatusCode::OK, "[{label}] a failed list wiped the registry: {} {}", r.status, r.text);
        let g = call(&st, "GET", &w.obj(), Some(&w.bob), None, Vec::new()).await;
        assert!(!names_secret(&g.text), "[{label}] the declarations were dropped by a failed reload: {}", g.text);
        w.fault.heal();
        w.fault.fail_get_blob(&w.sha_of(&format!("{}/{{id}}:open", w.root)));
        crate::executors::Executor::reload_all(exec.as_ref());
        let r = call(&st, "POST", &format!("/act/{}/1:open", w.root), Some(&w.bob), None, b"a b".to_vec()).await;
        assert_eq!(
            r.status,
            StatusCode::OK,
            "[{label}] a blob read error on a live entry replaced it: {} {}",
            r.status,
            r.text
        );
    }
}

// ---- 7: the script-tier amplifier -------------------------------------------------------------

/// One unreadable runner blob fails every verb of the tier: none of their declarations may drop.
async fn script_amplifier(rel: &str, lang: &str, src: &str, boot: fn(&AppState, &str)) {
    use crate::tests::require_artifact::Artifact;
    let Some(b) = bytes() else { return };
    let kind = if lang == "text/javascript" { Artifact::Js } else { Artifact::Py };
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    if !path.exists() {
        crate::tests::require_artifact::missing(kind, rel);
        return;
    }
    for backend in backends() {
        for fault in FAULTS {
            for role in ROLES {
                let w = World::seed(backend.store.clone(), &b).await;
                let seed = state(executor(backend.store.clone(), StoreRole::Server).unwrap(), backend.store.clone());
                boot(&seed, path.to_str().expect("utf8"));
                let label = format!("[{} {fault:?} {role:?} {lang}]", backend.name);
                for v in ["j", "k"] {
                    let route = format!("{}{v}/{{id}}:decl", w.root);
                    let up = call(
                        &seed,
                        "POST",
                        &format!("/act/modules?verb={route}&kind=action&exec=public&lang={lang}&wall_ms=30000"),
                        Some(&w.alice),
                        Some(lang),
                        src.as_bytes().to_vec(),
                    )
                    .await;
                    assert_eq!(up.status, StatusCode::CREATED, "{label} deploy {route}: {}", up.text);
                    w.declare(&seed, &route).await;
                    let body = format!(r#"{{"secret":"{SECRET_VALUE}","$policy":{OPEN_POLICY}}}"#);
                    let put = call(
                        &seed,
                        "PUT",
                        &format!("/act/{}{v}/1", w.root),
                        Some(&w.alice),
                        Some("application/json"),
                        body.into_bytes(),
                    )
                    .await;
                    assert!(put.status.is_success(), "{label} seed {v}: {} {}", put.status, put.text);
                }
                w.arm(&format!("{}j/{{id}}:decl", w.root), fault);
                assert_eq!(
                    w.sha_of(&format!("{}j/{{id}}:decl", w.root)),
                    w.sha_of(&format!("{}k/{{id}}:decl", w.root)),
                    "{label} control: both script verbs share the runner blob"
                );
                let (_e, st) = w.fresh(role);
                for v in ["j", "k"] {
                    let g = call(&st, "GET", &format!("/act/{}{v}/1", w.root), Some(&w.bob), None, Vec::new()).await;
                    assert_eq!(g.status, StatusCode::OK, "{label} control: object {v} is readable: {}", g.text);
                    assert!(
                        !names_secret(&g.text),
                        "{label} one unreadable runner blob dropped the declarations of script verb {v}: {}",
                        g.text
                    );
                    let r = w.probe(&st, &format!("getat {}{v}/1 secret", w.root)).await;
                    assert_eq!(r.text, "<none>", "{label} get-at on object {v}");
                }
            }
        }
    }
}

async fn fenced_javascript_runner_blob_does_not_drop_any_script_verbs_declarations() {
    script_amplifier(
        JS_REL,
        "text/javascript",
        r#"function invoke(i){ return "ok"; }"#,
        crate::bootstrap::bootstrap_js_runner,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fenced_verb_runs_cannot_transient_runner_cases() {
    crate::tests::test_support::run_async_cases!(
        fenced_verb_runs_again_after_the_store_heals_and_the_node_reloads,
        a_worker_that_cannot_list_deployments_answers_busy_to_every_request,
        a_reload_on_a_transient_read_error_keeps_the_registry,
        fenced_javascript_runner_blob_does_not_drop_any_script_verbs_declarations,
    );
}

async fn fenced_python_runner_blob_does_not_drop_any_script_verbs_declarations() {
    script_amplifier(
        PY_REL,
        "text/x-python",
        "def invoke(i):\n    return 'ok'\n",
        crate::bootstrap::bootstrap_py_runner,
    )
    .await;
}

// ---- 8: the ancestor hook -----------------------------------------------------------------------

/// A fenced, more specific hook still stops resolution: the ancestor's hook must not run in its place
/// (a hook can be paused by its owner, and the ancestor's owner never consented to run for this object).
async fn fenced_hook_still_shadows_the_ancestors_hook() {
    use crate::tests::require_artifact::Artifact;
    let Some(b) = bytes() else { return };
    let js = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(JS_REL);
    if !js.exists() {
        crate::tests::require_artifact::missing(Artifact::Js, JS_REL);
        return;
    }
    for backend in backends() {
        for fault in FAULTS {
            for role in ROLES {
                let w = World::seed(backend.store.clone(), &b).await;
                let seed = state(executor(backend.store.clone(), StoreRole::Server).unwrap(), backend.store.clone());
                crate::bootstrap::bootstrap_js_runner(&seed, js.to_str().expect("utf8"));
                let log = format!("{}hlog/x", w.root);
                let put = call(
                    &seed,
                    "PUT",
                    &format!("/act/{log}"),
                    Some(&w.alice),
                    Some("application/json"),
                    format!(r#"{{"x":"1","$policy":{OPEN_POLICY}}}"#).into_bytes(),
                )
                .await;
                assert!(put.status.is_success(), "seed the log: {} {}", put.status, put.text);
                let src = format!(
                    r#"function invoke(i){{ var e=JSON.parse(i); obj.setAt("{log}", String(e.object).replace(/[^A-Za-z0-9]/g,"_"), "1"); return "ok"; }}"#
                );
                let anc = format!("{}h/{{id}}:onCreate", w.root);
                let up = call(&seed, "POST", &format!("/act/modules?verb={anc}&kind=action&exec=public&object=allow&lang=text/javascript&wall_ms=30000"), Some(&w.alice), Some("text/javascript"), src.into_bytes()).await;
                assert_eq!(up.status, StatusCode::CREATED, "deploy the ancestor hook: {}", up.text);
                let specific = format!("{}h/a/{{id}}:onCreate", w.root);
                w.deploy(&seed, &w.alice, &specific, &w.wc, "").await;
                w.arm(&specific, fault);
                let (_e, st) = w.fresh(role);
                crate::bootstrap::bootstrap_js_runner(&st, js.to_str().expect("utf8"));
                let label = format!("[{} {fault:?} {role:?}]", backend.name);
                for o in ["b", "a"] {
                    let r = call(
                        &st,
                        "PUT",
                        &format!("/act/{}h/{o}/1", w.root),
                        Some(&w.alice),
                        Some("application/json"),
                        br#"{"k":"v"}"#.to_vec(),
                    )
                    .await;
                    assert!(r.status.is_success(), "{label} write {o}: {} {}", r.status, r.text);
                }
                let attrs = w.store.get_attrs(&log).unwrap_or_default();
                assert!(
                    attrs.contains_key(&format!("{}h_b_1", w.root)),
                    "{label} control: the ancestor hook runs where no more specific hook exists: {attrs:?}"
                );
                assert!(
                    !attrs.contains_key(&format!("{}h_a_1", w.root)),
                    "{label} the ancestor hook ran in place of the fenced one: {attrs:?}"
                );
            }
        }
    }
}

// ---- a failed admin reset ----------------------------------------------------------------------

/// A reset whose wipe fails leaves the store as it was, so the registry must still describe it: an
/// anonymous GET keeps hiding the owner-only property and the verbs still run.
async fn a_failed_reset_keeps_every_declaration() {
    let Some(b) = bytes() else { return };
    for backend in backends() {
        let w = World::seed(backend.store.clone(), &b).await;
        let (exec, st) = w.fresh(StoreRole::Server);
        let label = backend.name;
        let g = call(&st, "GET", &w.obj(), None, None, Vec::new()).await;
        assert!(!names_secret(&g.text), "[{label}] control: hidden before the reset: {}", g.text);
        w.fault.fail_wipe();
        assert!(exec.reset().is_err(), "[{label}] the reset must report the failed wipe");
        assert!(w.fault.injected() >= 1, "[{label}] the wipe fault fired");
        for who in [None, Some(w.bob.as_str())] {
            let g = call(&st, "GET", &w.obj(), who, None, Vec::new()).await;
            assert_eq!(g.status, StatusCode::OK, "[{label}] the object is still stored and readable: {}", g.text);
            assert!(
                !names_secret(&g.text),
                "[{label}] a failed reset left the registry empty and served an owner-only property: {}",
                g.text
            );
        }
        let g = call(&st, "GET", &w.obj(), Some(&w.alice), None, Vec::new()).await;
        assert!(names_secret(&g.text), "[{label}] control: the owner still reads it: {}", g.text);
        let r = call(&st, "POST", &format!("/act/{}/1:open", w.root), Some(&w.bob), None, b"a b c".to_vec()).await;
        assert_eq!(
            r.status,
            StatusCode::OK,
            "[{label}] the verb still runs after a failed reset: {} {}",
            r.status,
            r.text
        );
    }
}

/// The wipe got as far as the code blobs (the filesystem store removes them first) and then failed: the record
/// comes back fenced, so its declarations still apply and the verb answers 503.
async fn a_failed_reset_that_lost_the_code_blob_fences_the_verb() {
    let Some(b) = bytes() else { return };
    for backend in backends() {
        let w = World::seed(backend.store.clone(), &b).await;
        let (exec, st) = w.fresh(StoreRole::Server);
        let label = backend.name;
        w.arm(&format!("{}/{{id}}:open", w.root), Fault::Missing);
        w.fault.fail_wipe();
        assert!(exec.reset().is_err(), "[{label}] the reset must report the failed wipe");
        let g = call(&st, "GET", &w.obj(), None, None, Vec::new()).await;
        assert!(!names_secret(&g.text), "[{label}] a failed reset served an owner-only property: {}", g.text);
        let r = call(&st, "POST", &format!("/act/{}/1:open", w.root), Some(&w.bob), None, b"a b".to_vec()).await;
        assert_eq!(
            r.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "[{label}] the verb with no code answers 503: {}",
            r.text
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fenced_python_runner_still_reset_lost_cases() {
    crate::tests::test_support::run_async_cases!(
        fenced_python_runner_blob_does_not_drop_any_script_verbs_declarations,
        fenced_hook_still_shadows_the_ancestors_hook,
        a_failed_reset_keeps_every_declaration,
        a_failed_reset_that_lost_the_code_blob_fences_the_verb,
    );
}

/// A failed wipe and a failed list read together: the node cannot say what it holds, so every request is
/// refused until a reconcile reads the store again.
async fn a_failed_reset_that_cannot_list_deployments_refuses_until_a_reconcile() {
    let Some(b) = bytes() else { return };
    for backend in backends() {
        let w = World::seed(backend.store.clone(), &b).await;
        let (exec, st) = w.fresh(StoreRole::Server);
        let label = backend.name;
        w.fault.fail_wipe();
        w.fault.fail_deployments();
        assert!(exec.reset().is_err(), "[{label}] the reset must report the failed wipe");
        for (what, r) in [
            ("the data plane", call(&st, "GET", &w.obj(), None, None, Vec::new()).await),
            (
                "a verb",
                call(&st, "POST", &format!("/act/{}/1:open", w.root), Some(&w.bob), None, b"a b".to_vec()).await,
            ),
        ] {
            assert_eq!(
                r.status,
                StatusCode::SERVICE_UNAVAILABLE,
                "[{label}] {what} answered from an empty registry: {} {}",
                r.status,
                r.text
            );
            assert!(!names_secret(&r.text), "[{label}] {what} served the owner-only property: {}", r.text);
            assert_list_unread(&format!("[{label}] {what}"), &r);
        }
        w.fault.heal();
        crate::executors::Executor::reload_all(exec.as_ref());
        let g = call(&st, "GET", &w.obj(), None, None, Vec::new()).await;
        assert_eq!(
            g.status,
            StatusCode::OK,
            "[{label}] a reconcile that read the store lifts the refusal: {} {}",
            g.status,
            g.text
        );
        assert!(!names_secret(&g.text), "[{label}] the declarations apply again: {}", g.text);
    }
}

/// One request with an `Accept` header, answering only the status: an SSE subscribe that is admitted never ends.
async fn status_of(
    st: &Arc<AppState>,
    method: &str,
    path: &str,
    who: Option<&str>,
    accept: Option<&str>,
) -> StatusCode {
    let mut b = Request::builder().method(method).uri(path);
    if let Some(t) = who {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    if let Some(a) = accept {
        b = b.header(header::ACCEPT, a);
    }
    crate::grants::test_router(st).oneshot(b.body(Body::empty()).expect("request")).await.expect("response").status()
}

/// A request the refusal cell sends: what it is, the state, method, path, caller, content type and body.
type Case<'a> = (&'a str, &'a Arc<AppState>, &'a str, String, Option<&'a str>, Option<&'a str>, Vec<u8>);

/// `st` with the MCP facet mounted.
fn with_mcp(exec: Arc<WasmtimeExecutor>, store: Arc<dyn Store>) -> Arc<AppState> {
    let mut s = Arc::try_unwrap(state(exec, store)).unwrap_or_else(|_| panic!("state already shared"));
    s.mcp_enabled = true;
    Arc::new(s)
}

/// While the registry may not describe the store, every request that reads or writes object data or a
/// deployment is refused with one `503`, whatever door it comes through.
async fn a_node_that_cannot_say_what_it_holds_refuses_every_reader_and_writer() {
    let Some(b) = bytes() else { return };
    for backend in backends() {
        let w = World::seed(backend.store.clone(), &b).await;
        let (exec, st) = w.fresh(StoreRole::Server);
        let label = backend.name;
        let route = format!("{}/{{id}}:open", w.root);
        w.fault.fail_wipe();
        w.fault.fail_deployments();
        assert!(exec.reset().is_err(), "[{label}] the reset must report the failed wipe");
        let mcp = with_mcp(exec.clone(), st.store.clone());
        let list = format!("/act?prefix={}/&read_mask=secret&pageSize=100", w.root);
        let props = r#"{"dataProperties":[{"name":"secret","acl":{"read":["public"],"write":["public"]}}]}"#;
        let mcp_list = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
        let probe_body = w.probe.clone();
        let anon: Option<&str> = None;
        let (alice, bob) = (Some(w.alice.as_str()), Some(w.bob.as_str()));
        let cases: Vec<Case> = vec![
            ("the listing, anonymous", &st, "GET", list.clone(), anon, None, Vec::new()),
            ("the listing, another principal", &st, "GET", list.clone(), bob, None, Vec::new()),
            ("the unfiltered listing", &st, "GET", "/act".into(), bob, None, Vec::new()),
            ("an object subscribe", &st, "GET", w.obj(), bob, None, Vec::new()),
            ("a host-topic subscribe", &st, "GET", "/act/@host/checkpoint".into(), bob, None, Vec::new()),
            ("a data-plane write", &st, "PUT", w.obj(), bob, Some("application/json"), br#"{"secret":"x"}"#.to_vec()),
            ("a data-plane delete", &st, "DELETE", w.obj(), alice, None, Vec::new()),
            ("the policy meta read", &st, "GET", format!("{}?meta=policy", w.obj()), alice, None, Vec::new()),
            ("a verb meta read", &st, "GET", format!("/act/{route}/meta"), bob, None, Vec::new()),
            ("a verb code read", &st, "GET", format!("/act/{route}/code"), alice, None, Vec::new()),
            (
                "a verb properties write",
                &st,
                "PUT",
                format!("/act/{route}/props"),
                alice,
                Some("application/json"),
                props.as_bytes().to_vec(),
            ),
            ("a verb delete", &st, "DELETE", format!("/act/{route}"), alice, None, Vec::new()),
            (
                "a deploy over the verb",
                &st,
                "POST",
                format!("/act/modules?verb={route}&kind=action&exec=public&wall_ms=30000&object=allow"),
                bob,
                Some("application/wasm"),
                probe_body,
            ),
            ("an operations listing", &st, "GET", "/operations".into(), bob, None, Vec::new()),
            ("a schedule listing", &st, "GET", "/act/schedules".into(), bob, None, Vec::new()),
            ("a schedule read", &st, "GET", "/act/schedules/none".into(), bob, None, Vec::new()),
            ("a subscription listing", &st, "GET", "/act/subscriptions".into(), bob, None, Vec::new()),
            ("a subscription read", &st, "GET", "/act/subscriptions/none".into(), bob, None, Vec::new()),
            (
                "an MCP tool listing",
                &mcp,
                "POST",
                "/mcp".into(),
                bob,
                Some("application/json"),
                mcp_list.as_bytes().to_vec(),
            ),
        ];
        for (what, state, method, path, who, ctype, body) in cases {
            let sse = what.contains("subscribe");
            let r = if sse {
                let code = status_of(state, method, &path, who, Some("text/event-stream")).await;
                R { status: code, retry_after: None, text: String::new() }
            } else if what.contains("MCP") {
                let mut req = Request::builder()
                    .method(method)
                    .uri(&path)
                    .header(header::HOST, "localhost")
                    .header(header::ACCEPT, "application/json, text/event-stream")
                    .header("mcp-protocol-version", "2025-11-25");
                if let Some(t) = who {
                    req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
                }
                if let Some(c) = ctype {
                    req = req.header(header::CONTENT_TYPE, c);
                }
                let resp = crate::grants::test_router(state)
                    .oneshot(req.body(Body::from(body)).expect("request"))
                    .await
                    .expect("response");
                let (status, retry_after) = (
                    resp.status(),
                    resp.headers().get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()).map(String::from),
                );
                let text =
                    String::from_utf8_lossy(&axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body"))
                        .to_string();
                R { status, retry_after, text }
            } else {
                call(state, method, &path, who, ctype, body).await
            };
            assert_eq!(
                r.status,
                StatusCode::SERVICE_UNAVAILABLE,
                "[{label}] {what} answered while the registry is unknown: {} {}",
                r.status,
                r.text
            );
            assert!(!names_secret(&r.text), "[{label}] {what} served the owner-only property: {}", r.text);
            if !sse {
                assert_list_unread(&format!("[{label}] {what}"), &r);
            }
        }
        for (what, path) in [
            ("the liveness probe", "/healthz"),
            ("the readiness probe", "/readyz"),
            ("discovery", "/.well-known/restact"),
        ] {
            let code = status_of(&st, "GET", path, None, None).await;
            assert_eq!(code, StatusCode::OK, "[{label}] {what} stays open while the registry is unknown");
        }
        let stored = w.store.get_attrs(&format!("{}/1", w.root)).unwrap_or_default();
        assert_eq!(
            stored.get("secret").and_then(|v| v.as_str()),
            Some(SECRET_VALUE),
            "[{label}] a refused write changed the stored object"
        );
        assert!(w.store.deployment(&route).unwrap().is_some(), "[{label}] a refused delete removed the verb record");
        w.fault.heal();
        crate::executors::Executor::reload_all(exec.as_ref());
        let l = call(&st, "GET", &list, Some(&w.bob), None, Vec::new()).await;
        assert_eq!(l.status, StatusCode::OK, "[{label}] a reconcile lifts the refusal: {} {}", l.status, l.text);
        assert!(!names_secret(&l.text), "[{label}] the declarations apply again: {}", l.text);
    }
}

/// The operator's retry is a way out: a reset whose wipe succeeds leaves store and registry both empty, so
/// the refusal lifts without waiting for a reconcile (a filesystem store has none).
async fn a_reset_that_succeeds_lifts_the_refusal() {
    let Some(b) = bytes() else { return };
    // The wipe takes every row of the database, so it must not be the one other tests share.
    for backend in backends_own_db().await {
        let w = World::seed(backend.store.clone(), &b).await;
        let (exec, st) = w.fresh(StoreRole::Server);
        let label = backend.name;
        w.fault.fail_wipe();
        w.fault.fail_deployments();
        assert!(exec.reset().is_err(), "[{label}] the reset must report the failed wipe");
        assert_eq!(
            call(&st, "GET", &w.obj(), None, None, Vec::new()).await.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "[{label}] control: refused"
        );
        w.fault.heal();
        exec.reset().unwrap_or_else(|e| panic!("[{label}] the retried reset: {e:?}"));
        let g = call(&st, "GET", &w.obj(), None, None, Vec::new()).await;
        assert_eq!(
            g.status,
            StatusCode::NOT_FOUND,
            "[{label}] the store is empty and the node answers again: {} {}",
            g.status,
            g.text
        );
    }
}

/// The executor's own object primitives refuse too, for a caller that is not an HTTP request.
async fn the_object_primitives_refuse_while_the_registry_is_unknown() {
    use crate::executors::{Executor, ObjectRepr};
    let Some(b) = bytes() else { return };
    for backend in backends() {
        let w = World::seed(backend.store.clone(), &b).await;
        let (exec, _st) = w.fresh(StoreRole::Server);
        let label = backend.name;
        let who = crate::auth::Principal { subject: Some("bob-direct".into()), ..Default::default() };
        let path = format!("{}/1", w.root);
        w.fault.fail_wipe();
        w.fault.fail_deployments();
        assert!(exec.reset().is_err(), "[{label}] the reset must report the failed wipe");
        let mut incoming = crate::store::Attrs::new();
        incoming.insert("secret".into(), serde_json::json!("x"));
        assert!(
            matches!(Executor::object_get_repr(exec.as_ref(), &path, &who, None), ObjectRepr::Fault),
            "[{label}] a read answered from an empty registry"
        );
        let Err(refusal) = Executor::object_put(exec.as_ref(), &path, &who, incoming, None) else {
            panic!("[{label}] a write decided against an empty registry");
        };
        let (status, code, detail) = crate::http_util::invoke_error_parts(refusal);
        assert_eq!(
            (status, code.as_str(), detail.as_str()),
            (StatusCode::SERVICE_UNAVAILABLE, "unavailable", LIST_UNREAD),
            "[{label}] the primitive's refusal"
        );
        assert!(
            Executor::object_delete(exec.as_ref(), &path, &who, false, None).is_err(),
            "[{label}] a delete decided against an empty registry"
        );
        assert!(
            Executor::object_get_blob_checked(exec.as_ref(), &path, &who).is_err(),
            "[{label}] a blob read answered from an empty registry"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_reset_cannot_succeeds_primitives_cases() {
    crate::tests::test_support::run_async_cases!(
        a_failed_reset_that_cannot_list_deployments_refuses_until_a_reconcile,
        a_node_that_cannot_say_what_it_holds_refuses_every_reader_and_writer,
        a_reset_that_succeeds_lifts_the_refusal,
        the_object_primitives_refuse_while_the_registry_is_unknown,
    );
}

/// Under `RESTACT_ISOLATION=process` the parent answers the data plane itself, so it must refuse too.
async fn an_isolating_parent_refuses_while_the_registry_is_unknown() {
    use crate::executors::Executor;
    let Some(b) = bytes() else { return };
    for backend in backends() {
        let w = World::seed(backend.store.clone(), &b).await;
        let fs: Arc<dyn Store> = w.fault.clone();
        let coord: Arc<dyn crate::coordinator::Coordinator> =
            Arc::new(crate::coordinator::InProcessCoordinator::new(fs.clone()).expect("coordinator"));
        let inner = WasmtimeExecutor::with_backends(
            fs.clone(),
            coord,
            Arc::new(crate::quota::Quotas::from_env()),
            StoreRole::Server,
        )
        .expect("inner executor");
        let pe = Arc::new(crate::process_exec::ProcessExecutor::new(inner, None).expect("process executor"));
        let label = backend.name;
        let mut s = Arc::try_unwrap(crate::tests::http_tests::mk_state(
            pe.clone(),
            Some(crate::tests::grants_tests::SECRET.to_vec()),
            Default::default(),
        ))
        .unwrap_or_else(|_| panic!("state already shared"));
        s.store = fs;
        let st = Arc::new(s);
        w.fault.fail_wipe();
        w.fault.fail_deployments();
        assert!(Executor::reset(pe.as_ref()).is_err(), "[{label}] the reset must report the failed wipe");
        assert!(pe.restore_refusal().is_some(), "[{label}] the wrapper reports what the inner executor knows");
        let list = format!("/act?prefix={}/&read_mask=secret", w.root);
        for (what, method, path, who, ctype, body) in [
            ("the data plane", "GET", w.obj(), None, None, Vec::new()),
            ("a write", "PUT", w.obj(), Some(w.bob.as_str()), Some("application/json"), br#"{"secret":"x"}"#.to_vec()),
            ("the listing", "GET", list, Some(w.bob.as_str()), None, Vec::new()),
        ] {
            let r = call(&st, method, &path, who, ctype, body).await;
            assert_eq!(
                r.status,
                StatusCode::SERVICE_UNAVAILABLE,
                "[{label}] {what} answered from an empty registry: {} {}",
                r.status,
                r.text
            );
            assert!(!names_secret(&r.text), "[{label}] {what} served the owner-only property: {}", r.text);
            assert_list_unread(&format!("[{label}] {what} on an isolating parent"), &r);
        }
    }
}

// ---- a held entry superseded by code that cannot be read ---------------------------------------

/// A peer redeploys the verb with new code and narrows a property to owner-only. This node holds the old
/// runnable entry and cannot read the new blob: the narrowed declaration must apply at once.
async fn a_redeploy_that_narrows_a_property_applies_when_the_new_code_cannot_be_read() {
    let Some(b) = bytes() else { return };
    for backend in backends() {
        for fault in FAULTS {
            let w = World::seed(backend.store.clone(), &b).await;
            let route = format!("{}/{{id}}:open", w.root);
            let label = format!("[{} {fault:?}]", backend.name);
            // Start from a loose declaration: `secret` readable by anyone.
            let seed = state(executor(backend.store.clone(), StoreRole::Server).unwrap(), backend.store.clone());
            let loose = r#"{"dataProperties":[{"name":"secret","acl":{"read":["public"],"write":["owner"]}}]}"#;
            let r = call(
                &seed,
                "PUT",
                &format!("/act/{route}/props"),
                Some(&w.alice),
                Some("application/json"),
                loose.as_bytes().to_vec(),
            )
            .await;
            assert_eq!(r.status, StatusCode::NO_CONTENT, "{label} loosen: {}", r.text);
            let (node, st) = w.fresh(StoreRole::Server);
            let g = call(&st, "GET", &w.obj(), None, None, Vec::new()).await;
            assert!(names_secret(&g.text), "{label} control: the loose declaration lets anyone read it: {}", g.text);
            // A peer redeploys with different code and narrows the property again.
            let up = call(
                &seed,
                "POST",
                &format!("/act/modules?verb={route}&kind=action&exec=public&wall_ms=30000&object=allow"),
                Some(&w.alice),
                Some("application/wasm"),
                w.probe.clone(),
            )
            .await;
            assert_eq!(up.status, StatusCode::CREATED, "{label} peer redeploy: {}", up.text);
            w.declare(&seed, &route).await;
            let new_sha = w.sha_of(&route);
            match fault {
                Fault::Missing => w.fault.hide_blob(&new_sha),
                Fault::ReadError => w.fault.fail_get_blob(&new_sha),
            }
            crate::executors::Executor::reload_all(node.as_ref());
            let g = call(&st, "GET", &w.obj(), None, None, Vec::new()).await;
            assert!(
                !names_secret(&g.text),
                "{label} this node kept the old, looser declaration after the peer narrowed it: {}",
                g.text
            );
            let r = call(&st, "POST", &format!("/act/{}/1:open", w.root), Some(&w.bob), None, b"a b".to_vec()).await;
            assert_eq!(
                r.status,
                StatusCode::SERVICE_UNAVAILABLE,
                "{label} the superseded code must not run: {} {}",
                r.status,
                r.text
            );
        }
    }
}

// ---- a damaged blob is a permanent fault -------------------------------------------------------

/// Bytes that fail content-address verification do not heal on a retry: 503 with no `Retry-After`.
async fn a_damaged_code_blob_answers_unavailable_without_a_retry_hint() {
    let Some(b) = bytes() else { return };
    for backend in backends() {
        for role in ROLES {
            let w = World::seed(backend.store.clone(), &b).await;
            w.fault.corrupt_get_blob(&w.sha_of(&format!("{}/{{id}}:open", w.root)));
            let (_e, st) = w.fresh(role);
            let label = format!("[{} {role:?}]", backend.name);
            let r = call(&st, "POST", &format!("/act/{}/1:open", w.root), Some(&w.bob), None, b"a b".to_vec()).await;
            assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{label} a damaged blob answers 503: {}", r.text);
            assert_eq!(r.retry_after, None, "{label} a retry cannot clear damaged bytes");
            let g = call(&st, "GET", &w.obj(), None, None, Vec::new()).await;
            assert!(!names_secret(&g.text), "{label} the declarations still apply: {}", g.text);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_isolating_parent_narrows_code_cases() {
    crate::tests::test_support::run_async_cases!(
        an_isolating_parent_refuses_while_the_registry_is_unknown,
        a_redeploy_that_narrows_a_property_applies_when_the_new_code_cannot_be_read,
        a_damaged_code_blob_answers_unavailable_without_a_retry_hint,
    );
}
