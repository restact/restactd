//! The per-owner object-count cap (restact#391), over every site of the host that creates a
//! stored object. The store layer (counts, the typed refusal, the race, the Fs recount) is covered
//! by `store::objcount_tests` and `pg::store::tests::pg_oc_*`; this file covers what the host
//! does with that refusal and where it asks first.
//!
//! The rules under test:
//! - a creation that would carry an owner past the cap answers `429` with code `quota`, a detail
//!   naming objects and no `Retry-After`, and stores nothing; an update, and a creation after a
//!   delete, are not refused;
//! - the row's `$owner` is charged: the caller, the delegated subject, the verb's owner under
//!   `runs_as=owner`, the registrant for a lifecycle hook, and one shared `anonymous` count;
//! - a guest sees the refusal at the call with code `quota`; an atomic invocation discards its
//!   whole write set; a creation that lands between the call-time check and the commit is
//!   refused at the commit and nothing of the invocation persists;
//! - the count is judged before the ancestor-claim probe, the operator's ancestor-claim signal
//!   does not exempt it, a hidden object answers like an empty path, and a reown is never refused.
//!
//! Each test loops its own `backends(cap)` (Mem, Fs and, under `--features postgres` with
//! `RESTACT_DATABASE_URL`, PostgreSQL), every store opened with the cap under test. PostgreSQL
//! shares one database across tests, so every principal and path carries a unique tag. The
//! verb-tier tests need the js-runner artifact: they skip with a note when it is absent and panic
//! under `RESTACT_REQUIRE_JS=1`. The process-isolation run of the same behavior is the `objects`
//! leg of `scripts/quota-test.sh`; the boot refusals and the worker hand-over are
//! `host/tests/object_count_391.rs`.
//!
//! Every test that holds or intercepts something asserts that the intercept fired.

use crate::store::AttrsExt;
use std::collections::BTreeMap;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::policy::ObjectBinding;
use crate::store::{
    Cursor, DeploymentRecord, FsStore, GrantPatch, GrantRecord, MemStore, Query, QueryRow, RegistrationRecord,
    SecretRotation, Store,
};
use crate::tests::anchored_definitions_tests::have_runner;
use crate::tests::grants_tests::{token, uniq, SECRET};
use crate::tests::http_tests::{mk_state_bound, with_reown_policy};
use crate::tests::secrets_rig::Vault;
use crate::tests::test_support::put_secret_request;
use crate::wasm_exec::secret_records::record_key;
use crate::wasm_exec::WasmtimeExecutor;

// ---- backends ------------------------------------------------------------------------------

struct Be {
    name: &'static str,
    store: Arc<dyn Store>,
    dir: Option<tempfile::TempDir>,
    #[cfg(feature = "postgres")]
    _pg: Option<std::sync::RwLockReadGuard<'static, ()>>,
}

#[cfg(feature = "postgres")]
fn pg_url() -> Option<String> {
    let url = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty());
    if url.is_none() {
        assert!(
            std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
            "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
        );
        eprintln!("SKIP postgres leg of object_count_tests: RESTACT_DATABASE_URL unset");
    }
    url
}

#[cfg(feature = "postgres")]
fn pg_store(url: &str, cap: Option<u64>) -> Arc<dyn Store> {
    let backend = crate::pg::test_support::backend(url).expect("connect the PostgreSQL test backend");
    Arc::new(crate::pg::PgStore::from_backend_with_object_cap(backend, cap))
}

/// Mem, Fs and (when configured) PostgreSQL stores, each opened with `cap`.
fn backends(cap: Option<u64>) -> Vec<Be> {
    let mut v = vec![Be {
        name: "mem",
        store: Arc::new(MemStore::with_object_cap(cap)),
        dir: None,
        #[cfg(feature = "postgres")]
        _pg: None,
    }];
    let dir = tempfile::tempdir().expect("tempdir");
    let fs = FsStore::open_with_object_cap(dir.path(), cap).expect("open FsStore");
    v.push(Be {
        name: "fs",
        store: Arc::new(fs),
        dir: Some(dir),
        #[cfg(feature = "postgres")]
        _pg: None,
    });
    #[cfg(feature = "postgres")]
    if let Some(url) = pg_url() {
        let guard = crate::tests::grants_tests::PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
        v.push(Be { name: "postgres", store: pg_store(&url, cap), dir: None, _pg: Some(guard) });
    }
    // RESTACT_OC_ONLY=postgres (or mem, fs) runs one backend, to see a single leg on its own.
    if let Ok(only) = std::env::var("RESTACT_OC_ONLY") {
        v.retain(|b| b.name == only);
    }
    v
}

/// Mem and Fs only: for a cell whose principal is the shared `anonymous` (its count outlives the
/// test on a persistent PostgreSQL database) or that resets the whole store.
fn local_backends(cap: Option<u64>) -> Vec<Be> {
    backends(cap).into_iter().filter(|b| b.name != "postgres").collect()
}

// ---- state ---------------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Cfg {
    binding: ObjectBinding,
    /// Policy inheritance on: with auth, this turns the ancestor-creation guard on.
    inheritance: bool,
    atomic: bool,
    auth: bool,
}

impl Cfg {
    const PLAIN: Cfg = Cfg { binding: ObjectBinding::Implicit, inheritance: false, atomic: false, auth: true };
    const GUARDED: Cfg = Cfg { binding: ObjectBinding::Implicit, inheritance: true, atomic: false, auth: true };
    const OPEN: Cfg = Cfg { binding: ObjectBinding::Implicit, inheritance: false, atomic: false, auth: false };
    fn atomic(self, on: bool) -> Cfg {
        Cfg { atomic: on, ..self }
    }
}

/// A host over `store` whose executor and state share ONE coordinator (as `serve()` wires them),
/// with the JS tier when `runner` is given, secrets over `vault`, and `sub:op` as the
/// operator for `/admin/reown` and `/admin/reset`.
fn state(store: Arc<dyn Store>, cfg: Cfg, runner: Option<&str>, vault: Arc<Vault>) -> Arc<AppState> {
    state_with(store, cfg, runner, vault, |_| {})
}

/// [`state`], with `setup` run on the executor before the host is built (native verbs).
fn state_with(
    store: Arc<dyn Store>,
    cfg: Cfg,
    runner: Option<&str>,
    vault: Arc<Vault>,
    setup: impl FnOnce(&mut WasmtimeExecutor),
) -> Arc<AppState> {
    let coord: Arc<dyn crate::coordinator::Coordinator> =
        Arc::new(crate::coordinator::InProcessCoordinator::new(store.clone()).expect("coordinator"));
    let mut exec = WasmtimeExecutor::with_backends(
        store.clone(),
        coord.clone(),
        Arc::new(crate::quota::Quotas::from_env()),
        crate::wasm_exec::StoreRole::Server,
    )
    .expect("executor");
    setup(&mut exec);
    exec.set_atomic_invocation(cfg.atomic);
    exec.set_policy_inheritance(cfg.inheritance);
    exec.set_secrets_backend(vault.clone());
    let guard_on = cfg.auth;
    exec.set_ancestry_guard(crate::ancestry_guard::AncestryGuard::from_config(cfg.auth, cfg.binding.is_coupled()));
    let jwt = cfg.auth.then(|| SECRET.to_vec());
    let st = mk_state_bound(Arc::new(exec), jwt, Default::default(), cfg.binding);
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    st.coordinator = coord;
    st.policy_inheritance = cfg.inheritance;
    st.ancestry_guard = guard_on;
    st.secrets_backend = Some(vault);
    st.reset_policy = Some(crate::policy::parse_subjects(&["sub:op".to_string()]));
    let st = with_reown_policy(Arc::new(st), &["sub:op"]);
    if let Some(r) = runner {
        crate::bootstrap::bootstrap_js_runner(&st, r);
    }
    st
}

fn plain(store: Arc<dyn Store>, cfg: Cfg, runner: Option<&str>) -> Arc<AppState> {
    state(store, cfg, runner, Arc::new(Vault::default()))
}

// ---- requests and assertions ---------------------------------------------------------------

struct R {
    status: StatusCode,
    headers: HeaderMap,
    text: String,
    json: Value,
}

async fn call(
    st: &Arc<AppState>,
    method: &str,
    uri: &str,
    bearer: Option<&str>,
    headers: &[(&str, &str)],
    ctype: Option<&str>,
    body: &str,
) -> R {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(t) = bearer {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    if let Some(c) = ctype {
        b = b.header(header::CONTENT_TYPE, c);
    }
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    respond(st, b.body(Body::from(body.to_string())).expect("request")).await
}

async fn respond(st: &Arc<AppState>, req: Request<Body>) -> R {
    let resp = crate::grants::test_router(st).oneshot(req).await.expect("response");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    R { status, headers, text, json }
}

/// A request as principal `who` (`None`: anonymous, no credential).
async fn req(st: &Arc<AppState>, method: &str, uri: &str, who: Option<&str>, ctype: Option<&str>, body: &str) -> R {
    let tok = who.map(token);
    call(st, method, uri, tok.as_deref(), &[], ctype, body).await
}

async fn put_json(st: &Arc<AppState>, who: &str, path: &str) -> R {
    req(st, "PUT", &format!("/act/{path}"), Some(who), Some("application/json"), r#"{"k":"v"}"#).await
}

async fn put_blob(st: &Arc<AppState>, who: &str, path: &str) -> R {
    req(st, "PUT", &format!("/act/{path}"), Some(who), Some("application/octet-stream"), "raw-bytes").await
}

async fn put_secret(st: &Arc<AppState>, who: &str, name: &str) -> R {
    respond(st, put_secret_request(Some(&token(who)), name, "s3cret")).await
}

async fn delete(st: &Arc<AppState>, who: &str, path: &str) -> R {
    req(st, "DELETE", &format!("/act/{path}"), Some(who), None, "").await
}

async fn deploy_js(st: &Arc<AppState>, who: &str, query: &str, src: &str) -> R {
    let uri = format!("/act/modules?{query}&lang=text/javascript&wall_ms=30000");
    req(st, "POST", &uri, Some(who), Some("text/javascript"), src).await
}

async fn invoke(st: &Arc<AppState>, who: Option<&str>, route: &str) -> R {
    req(st, "POST", &format!("/act/{route}"), who, None, "").await
}

/// The refusal: `429`, the code `quota`, a detail naming the objects, and no `Retry-After`.
#[track_caller]
fn assert_quota(r: &R, ctx: &str) {
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{ctx}: want 429 quota, got {}: {}", r.status, r.text);
    assert_eq!(r.json["restact_code"], "quota", "{ctx}: {}", r.text);
    let detail = r.json["detail"].as_str().unwrap_or("");
    assert!(detail.contains("objects"), "{ctx}: the detail names the objects dimension: {detail:?}");
    assert!(
        r.headers.get(header::RETRY_AFTER).is_none(),
        "{ctx}: waiting does not help, so no Retry-After: {:?}",
        r.headers
    );
}

#[track_caller]
fn assert_created(r: &R, ctx: &str) {
    assert_eq!(r.status, StatusCode::CREATED, "{ctx}: want a created object (201), got {}: {}", r.status, r.text);
}

fn tag() -> String {
    uniq("o").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase()
}

/// A principal name unique to this run (shared PostgreSQL databases are never truncated).
fn who(t: &str, name: &str) -> String {
    format!("{name}{t}")
}

fn exists(st: &Arc<AppState>, path: &str) -> bool {
    !st.store.get_attrs(path).expect("get_attrs").is_empty()
}

fn owner_of(st: &Arc<AppState>, path: &str) -> Option<String> {
    st.store.get_attrs(path).expect("get_attrs").str_of("$owner").map(String::from)
}

fn count(st: &Arc<AppState>, owner: &str) -> u64 {
    st.store.owner_object_count(owner).expect("owner_object_count")
}

/// The exact count, derived from the rows themselves (independent of the store's tally).
#[track_caller]
fn assert_exact(st: &Arc<AppState>, owner: &str, paths: &[String], want: u64, ctx: &str) {
    let rows = paths.iter().filter(|p| owner_of(st, p).as_deref() == Some(owner)).count() as u64;
    assert_eq!(rows, want, "{ctx}: rows owned by {owner} among {paths:?}");
    assert_eq!(count(st, owner), want, "{ctx}: the tally for {owner} equals a recount of the rows");
}

fn seed(st: &Arc<AppState>, path: &str, owner: &str) {
    let m = BTreeMap::from([
        ("k".to_string(), serde_json::Value::from("v".to_string())),
        ("$owner".to_string(), serde_json::Value::from(owner.to_string())),
    ]);
    st.store.put_attrs(path, &m).expect("seed");
}

async fn wait_for(what: &str, f: impl Fn() -> bool) -> bool {
    for _ in 0..100 {
        if f() {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    eprintln!("  (gave up waiting for {what})");
    false
}

// ---- H1: the data plane --------------------------------------------------------------------

async fn h1_a_json_put_creating_past_the_cap_is_429_and_stores_nothing() {
    for b in backends(Some(2)) {
        let n = b.name;
        let st = plain(b.store.clone(), Cfg::PLAIN, None);
        let t = tag();
        let (alice, bob) = (who(&t, "alice"), who(&t, "bob"));
        let paths: Vec<String> = ["a", "b", "c"].iter().map(|x| format!("{t}/{x}")).collect();
        assert_created(&put_json(&st, &alice, &paths[0]).await, &format!("[{n}] first"));
        assert_created(&put_json(&st, &alice, &paths[1]).await, &format!("[{n}] second"));
        assert_eq!(count(&st, &alice), 2, "[{n}] control: the cap is reached");

        let r = put_json(&st, &alice, &paths[2]).await;
        assert_quota(&r, &format!("[{n}] the third creation"));
        assert!(!exists(&st, &paths[2]), "[{n}] a refused creation stores nothing");
        assert_exact(&st, &alice, &paths, 2, &format!("[{n}] after the refusal"));

        // An update at the cap is not a creation.
        let r = put_json(&st, &alice, &paths[0]).await;
        assert!(r.status.is_success(), "[{n}] an update at the cap succeeds: {} {}", r.status, r.text);
        // Another principal has its own count.
        assert_created(&put_json(&st, &bob, &format!("{t}/b1")).await, &format!("[{n}] bob is unaffected"));
        // A delete frees a slot, and only for the row's owner.
        let r = delete(&st, &alice, &paths[1]).await;
        assert!(r.status.is_success(), "[{n}] delete: {} {}", r.status, r.text);
        assert_eq!(count(&st, &alice), 1, "[{n}] the delete credited alice");
        assert_created(&put_json(&st, &alice, &paths[2]).await, &format!("[{n}] a creation after a delete"));
        assert_exact(&st, &alice, &paths, 2, &format!("[{n}] at the end"));
    }
}

// ---- H2: blobs and secrets ------------------------------------------------------------------

async fn h2_blob_and_secret_creations_past_the_cap_are_429_and_write_no_secret() {
    for b in backends(Some(2)) {
        let n = b.name;
        let vault = Arc::new(Vault::default());
        let st = state(b.store.clone(), Cfg::PLAIN, None, vault.clone());
        let t = tag();
        let (alice, bob) = (who(&t, "alice"), who(&t, "bob"));
        assert_created(&put_json(&st, &alice, &format!("{t}/j")).await, &format!("[{n}]"));
        assert_created(&put_blob(&st, &alice, &format!("{t}/bl")).await, &format!("[{n}]"));
        assert_eq!(count(&st, &alice), 2, "[{n}] control: the cap is reached");

        assert_quota(&put_blob(&st, &alice, &format!("{t}/bl2")).await, &format!("[{n}] a blob creation"));
        assert!(!exists(&st, &format!("{t}/bl2")), "[{n}] no blob row stored");
        let refused = format!("ws/{t}/s1");
        assert_quota(&put_secret(&st, &alice, &refused).await, &format!("[{n}] a secret's creation"));
        assert!(!exists(&st, &record_key(&refused)), "[{n}] no secret's record stored");
        assert_eq!(vault.calls("put"), 0, "[{n}] the refused creation wrote no value to the secrets backend");

        let r = put_blob(&st, &alice, &format!("{t}/bl")).await;
        assert!(r.status.is_success(), "[{n}] overwriting a blob at the cap succeeds: {} {}", r.status, r.text);

        // Controls: below the cap the same writes go through and the backend is live (the check above is not vacuous).
        assert_created(&put_blob(&st, &bob, &format!("{t}/bb")).await, &format!("[{n}] control blob"));
        let stored = format!("ws/{t}/s2");
        let r = put_secret(&st, &bob, &stored).await;
        assert!(r.status.is_success(), "[{n}] control secret");
        assert!(exists(&st, &record_key(&stored)), "[{n}] control: its record is stored");
        assert_eq!(vault.calls("put"), 1, "[{n}] control: an in-cap secret write reaches the backend");
        assert_eq!(count(&st, &alice), 2, "[{n}] alice's count is unchanged by all of it");
    }
}

// ---- H4, H5, H6: the verb tier --------------------------------------------------------------

fn set_at_caught(target: &str) -> String {
    format!(
        r#"function invoke(i){{ try {{ obj.setAt("{target}","k","v"); return "no-error"; }} catch(e){{ return "caught:" + (String(e && e.message).indexOf("quota") >= 0 ? "quota" : String(e && e.message)); }} }}"#
    )
}
fn set_at_src(target: &str) -> String {
    format!(r#"function invoke(i){{ obj.setAt("{target}","k","v"); return "ok"; }}"#)
}
const BOUND_SET: &str = r#"function invoke(i){ obj.set("k","v"); return "ok"; }"#;
const BOUND_SET_CAUGHT: &str = r#"function invoke(i){ try { obj.set("k","v"); return "no-error"; } catch(e){ return "caught:" + (String(e && e.message).indexOf("quota") >= 0 ? "quota" : String(e && e.message)); } }"#;

async fn h4_a_verb_creating_past_the_cap_gets_the_quota_code_at_the_call() {
    let Some(runner) = have_runner() else { return };
    for atomic in [false, true] {
        for b in backends(Some(2)) {
            let n = format!("{} atomic={atomic}", b.name);
            let st = plain(b.store.clone(), Cfg::PLAIN.atomic(atomic), Some(&runner));
            let t = tag();
            let (alice, bob) = (who(&t, "alice"), who(&t, "bob"));
            let shared = format!("{t}/shared");
            for (name, src) in [
                ("mk", BOUND_SET.to_string()),
                ("try", BOUND_SET_CAUGHT.to_string()),
                ("at", set_at_src(&shared)),
                ("atry", set_at_caught(&shared)),
            ] {
                let r = deploy_js(&st, &alice, &format!("verb={t}/{{id}}:{name}&kind=action&exec=public"), &src).await;
                assert_eq!(r.status, StatusCode::CREATED, "[{n}] deploy {name}: {}", r.text);
            }
            let (o1, o2) = (format!("{t}/o1"), format!("{t}/o2"));
            seed(&st, &o1, &alice);
            seed(&st, &o2, &alice);
            assert_eq!(count(&st, &alice), 2, "[{n}] control: alice is at the cap");

            let r = invoke(&st, Some(&alice), &format!("{t}/7:mk")).await;
            assert_quota(&r, &format!("[{n}] bound set, uncaught"));
            let r = invoke(&st, Some(&alice), &format!("{t}/7:try")).await;
            assert_eq!(r.status, StatusCode::OK, "[{n}] a verb that catches keeps its frame: {}", r.text);
            assert!(r.text.contains("caught:quota"), "[{n}] the verb sees the code quota: {}", r.text);
            let r = invoke(&st, Some(&alice), &format!("{t}/8:at")).await;
            assert_quota(&r, &format!("[{n}] set-at, uncaught"));
            let r = invoke(&st, Some(&alice), &format!("{t}/8:atry")).await;
            assert_eq!(r.status, StatusCode::OK, "[{n}] {}", r.text);
            assert!(r.text.contains("caught:quota"), "[{n}] set-at: the verb sees the code quota: {}", r.text);
            for p in [format!("{t}/7"), shared.clone()] {
                assert!(!exists(&st, &p), "[{n}] nothing stored at {p}");
            }
            assert_exact(
                &st,
                &alice,
                &[o1.clone(), o2.clone(), format!("{t}/7"), shared.clone()],
                2,
                &format!("[{n}] after the refusals"),
            );

            // Controls: the same verbs for a principal below the cap, and an update at the cap.
            let r = invoke(&st, Some(&bob), &format!("{t}/9:mk")).await;
            assert_eq!(r.status, StatusCode::OK, "[{n}] control: bob creates through the bound set: {}", r.text);
            assert_eq!(
                owner_of(&st, &format!("{t}/9")).as_deref(),
                Some(bob.as_str()),
                "[{n}] the caller owns what it created"
            );
            let r = invoke(&st, Some(&alice), &format!("{t}/o1:mk")).await;
            assert_eq!(
                r.status,
                StatusCode::OK,
                "[{n}] control: a bound set on alice's existing object is an update: {}",
                r.text
            );
        }
    }
}

/// One invocation that creates more objects than the owner has left. Atomically, the whole write
/// set is discarded; either way the answer is `429` and the count never passes the cap.
async fn h5_an_invocation_creating_more_than_the_remaining_budget_is_429() {
    let Some(runner) = have_runner() else { return };
    for atomic in [false, true] {
        for b in backends(Some(3)) {
            let n = format!("{} atomic={atomic}", b.name);
            let st = plain(b.store.clone(), Cfg::PLAIN.atomic(atomic), Some(&runner));
            let t = tag();
            let alice = who(&t, "alice");
            let xs: Vec<String> = (1..=3).map(|i| format!("{t}/x{i}")).collect();
            let many = format!(
                r#"function invoke(i){{ obj.setAt("{}","k","v"); obj.setAt("{}","k","v"); obj.setAt("{}","k","v"); return "ok"; }}"#,
                xs[0], xs[1], xs[2]
            );
            let two = format!(
                r#"function invoke(i){{ obj.setAt("{}","k","v"); obj.setAt("{}","k","v"); return "ok"; }}"#,
                xs[0], xs[1]
            );
            for (name, src) in [("many", many), ("two", two)] {
                let r = deploy_js(&st, &alice, &format!("verb={t}/{name}:go&kind=action&exec=public"), &src).await;
                assert_eq!(r.status, StatusCode::CREATED, "[{n}] deploy {name}: {}", r.text);
            }
            let held = format!("{t}/held");
            seed(&st, &held, &alice);

            let r = invoke(&st, Some(&alice), &format!("{t}/many:go")).await;
            assert_quota(&r, &format!("[{n}] three creations with two slots left"));
            let mut all = xs.clone();
            all.push(held.clone());
            let c = count(&st, &alice);
            assert!(c <= 3, "[{n}] the count never passes the cap: {c}");
            if atomic {
                assert!(xs.iter().all(|x| !exists(&st, x)), "[{n}] an atomic invocation discards its whole write set");
                assert_eq!(c, 1, "[{n}] and the count is where it was");
            }
            assert_exact(&st, &alice, &all, c, &format!("[{n}] the tally equals the rows"));

            // Control: two creations fit in what is left (after the atomic discard; non-atomically
            // the refused run may have left some behind, so the control is only for the atomic run).
            if atomic {
                let r = invoke(&st, Some(&alice), &format!("{t}/two:go")).await;
                assert_eq!(r.status, StatusCode::OK, "[{n}] control: two creations fit: {}", r.text);
                assert_eq!(count(&st, &alice), 3, "[{n}] control");
            }
        }
    }
}

type BeforeWrite = Option<(String, Box<dyn FnOnce() + Send>)>;

/// A store that can run one closure just before the first write that touches `target`, counts
/// ancestor probes, and otherwise passes everything through.
struct Spy {
    inner: Arc<dyn Store>,
    target: Mutex<BeforeWrite>,
    fired: AtomicUsize,
    probes: AtomicUsize,
    /// The paths of every row read, and how many times an owner's object count was read.
    reads: Mutex<Vec<String>>,
    count_reads: AtomicUsize,
}

impl Spy {
    fn new(inner: Arc<dyn Store>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            target: Mutex::new(None),
            fired: AtomicUsize::new(0),
            probes: AtomicUsize::new(0),
            reads: Mutex::new(Vec::new()),
            count_reads: AtomicUsize::new(0),
        })
    }
    /// Run `f` right before the next write that touches `path`.
    fn before_write_of(&self, path: &str, f: Box<dyn FnOnce() + Send>) {
        *self.target.lock().unwrap() = Some((path.to_string(), f));
    }
    fn fire_if<'a>(&self, mut paths: impl Iterator<Item = &'a str>) {
        let mut g = self.target.lock().unwrap();
        if g.as_ref().is_some_and(|(t, _)| paths.any(|p| p == t)) {
            let (_, f) = g.take().expect("armed");
            drop(g);
            self.fired.fetch_add(1, Ordering::SeqCst);
            f();
        }
    }
}

impl Store for Spy {
    fn put_blob(&self, a: &str, b: &[u8]) -> io::Result<()> {
        self.inner.put_blob(a, b)
    }
    fn put_data_blob(&self, a: &str, b: &[u8], pin: &crate::store::BlobPin) -> io::Result<()> {
        self.inner.put_data_blob(a, b, pin)
    }
    fn release_blob_pins(&self, scope: &str, tree: Option<&str>) -> io::Result<crate::store::Reclaimed> {
        self.inner.release_blob_pins(scope, tree)
    }
    fn discard_writer_temp(&self, pid: u32) -> io::Result<()> {
        self.inner.discard_writer_temp(pid)
    }
    fn recount_blob_refs(&self) -> io::Result<()> {
        self.inner.recount_blob_refs()
    }
    fn reclaim_unreferenced_blobs(&self) -> io::Result<crate::store::Reclaimed> {
        self.inner.reclaim_unreferenced_blobs()
    }
    fn get_blob_bounded(&self, a: &str, max: u64) -> io::Result<crate::store::BlobRead> {
        self.inner.get_blob_bounded(a, max)
    }
    fn put_deployment(&self, r: &DeploymentRecord) -> io::Result<()> {
        self.inner.put_deployment(r)
    }
    fn deployments(&self) -> io::Result<Vec<DeploymentRecord>> {
        self.inner.deployments()
    }
    fn deployment(&self, route: &str) -> io::Result<Option<DeploymentRecord>> {
        self.inner.deployment(route)
    }
    fn delete_deployment(&self, r: &str) -> io::Result<()> {
        self.inner.delete_deployment(r)
    }
    fn label(&self) -> &'static str {
        self.inner.label()
    }
    fn backend_tag(&self) -> &'static str {
        self.inner.backend_tag()
    }
    fn get_attrs(&self, p: &str) -> io::Result<crate::store::Attrs> {
        self.reads.lock().unwrap().push(p.to_string());
        self.inner.get_attrs(p)
    }
    fn put_attrs(&self, p: &str, a: &crate::store::Attrs) -> io::Result<()> {
        self.fire_if(std::iter::once(p));
        self.inner.put_attrs(p, a)
    }
    fn put_attrs_batch(&self, w: &[(String, crate::store::Attrs)]) -> io::Result<()> {
        self.fire_if(w.iter().map(|(p, _)| p.as_str()));
        self.inner.put_attrs_batch(w)
    }
    fn put_delete_batch(&self, w: &[(String, crate::store::Attrs)], d: &[String]) -> io::Result<()> {
        self.fire_if(w.iter().map(|(p, _)| p.as_str()));
        self.inner.put_delete_batch(w, d)
    }
    fn delete_attrs(&self, p: &str) -> io::Result<()> {
        self.inner.delete_attrs(p)
    }
    fn object_cap(&self) -> Option<u64> {
        self.inner.object_cap()
    }
    fn owner_object_count(&self, o: &str) -> io::Result<u64> {
        self.count_reads.fetch_add(1, Ordering::SeqCst);
        self.inner.owner_object_count(o)
    }
    fn storage_cap(&self) -> Option<u64> {
        self.inner.storage_cap()
    }
    fn owner_stored_bytes(&self, o: &str) -> std::io::Result<u64> {
        self.inner.owner_stored_bytes(o)
    }
    fn put_attrs_owner_move(&self, p: &str, a: &crate::store::Attrs) -> io::Result<()> {
        self.inner.put_attrs_owner_move(p, a)
    }
    fn recount_owner_objects(&self) -> io::Result<()> {
        self.inner.recount_owner_objects()
    }
    fn list_objects(&self) -> io::Result<Vec<String>> {
        self.inner.list_objects()
    }
    fn object_children(
        &self,
        parent: &str,
        after: Option<&str>,
        limit: usize,
    ) -> std::io::Result<(Vec<String>, Option<String>)> {
        self.inner.object_children(parent, after, limit)
    }
    fn probe_foreign_descendant(
        &self,
        prefix: &str,
        owner: Option<&str>,
        bound: usize,
    ) -> io::Result<crate::store::Probe> {
        self.probes.fetch_add(1, Ordering::SeqCst);
        self.inner.probe_foreign_descendant(prefix, owner, bound)
    }
    fn note_foreign_write(&self) {
        self.inner.note_foreign_write()
    }
    fn ordered_query_scans_prefix(&self) -> bool {
        self.inner.ordered_query_scans_prefix()
    }
    fn query(&self, q: &Query) -> io::Result<(Vec<QueryRow>, Option<Cursor>)> {
        self.inner.query(q)
    }
    fn put_registration(&self, r: &RegistrationRecord) -> io::Result<()> {
        self.inner.put_registration(r)
    }
    fn create_registration(&self, r: &RegistrationRecord, cap: usize) -> io::Result<bool> {
        self.inner.create_registration(r, cap)
    }
    fn registrations(&self) -> io::Result<Vec<RegistrationRecord>> {
        self.inner.registrations()
    }
    fn delete_registration(&self, id: &str) -> io::Result<()> {
        self.inner.delete_registration(id)
    }
    fn registration_present_shared(&self, id: &str) -> io::Result<Option<bool>> {
        self.inner.registration_present_shared(id)
    }
    fn put_grant(&self, r: &GrantRecord) -> io::Result<()> {
        self.inner.put_grant(r)
    }
    fn create_grant_record(&self, r: &GrantRecord, now: u64, prune: usize, cap: usize) -> io::Result<Option<usize>> {
        self.inner.create_grant_record(r, now, prune, cap)
    }
    fn record_exchange(&self, id: &str, now: u64, r: Option<&SecretRotation>) -> io::Result<Option<GrantRecord>> {
        self.inner.record_exchange(id, now, r)
    }
    fn consume_client_code(&self, h: &str) -> io::Result<Option<GrantRecord>> {
        self.inner.consume_client_code(h)
    }
    fn set_initial_secret(&self, id: &str, now: u64, h: &str) -> io::Result<bool> {
        self.inner.set_initial_secret(id, now, h)
    }
    fn patch_grant_fields(&self, id: &str, subject: &str, now: u64, p: &GrantPatch) -> io::Result<Option<GrantRecord>> {
        self.inner.patch_grant_fields(id, subject, now, p)
    }
    fn grants(&self) -> io::Result<Vec<GrantRecord>> {
        self.inner.grants()
    }
    fn delete_grant(&self, id: &str) -> io::Result<()> {
        self.inner.delete_grant(id)
    }
    fn grants_of_subject(&self, s: &str) -> io::Result<Vec<GrantRecord>> {
        self.inner.grants_of_subject(s)
    }
    fn exchanged_grants_for_actor(&self, a: &str) -> io::Result<Vec<GrantRecord>> {
        self.inner.exchanged_grants_for_actor(a)
    }
    fn grants_for_actor(&self, a: &str) -> io::Result<Vec<GrantRecord>> {
        self.inner.grants_for_actor(a)
    }
    fn wipe_all(&self) -> io::Result<()> {
        self.inner.wipe_all()
    }
    fn page_token_key(&self, fresh: &[u8; 32]) -> io::Result<zeroize::Zeroizing<[u8; 32]>> {
        self.inner.page_token_key(fresh)
    }
    fn load_page_token_key(&self) -> io::Result<Option<zeroize::Zeroizing<[u8; 32]>>> {
        self.inner.load_page_token_key()
    }
    fn load_identity_key(&self) -> std::io::Result<Option<zeroize::Zeroizing<[u8; 32]>>> {
        self.inner.load_identity_key()
    }
    fn put_identity_key(&self, key: &[u8; 32], replace: bool) -> std::io::Result<zeroize::Zeroizing<[u8; 32]>> {
        self.inner.put_identity_key(key, replace)
    }
    fn identity_key_id(&self) -> std::io::Result<Option<[u8; 32]>> {
        self.inner.identity_key_id()
    }
    fn put_identity_key_id(&self, id: &[u8; 32]) -> std::io::Result<()> {
        self.inner.put_identity_key_id(id)
    }
    fn identity_mode(&self) -> std::io::Result<Option<crate::identity::IdentityMode>> {
        self.inner.identity_mode()
    }
    fn put_identity_mode(&self, mode: crate::identity::IdentityMode) -> std::io::Result<()> {
        self.inner.put_identity_mode(mode)
    }
    fn checkpoint(&self, dest: &std::path::Path) -> io::Result<()> {
        self.inner.checkpoint(dest)
    }
}

/// A creation by the same owner lands between the call-time check and the commit. The commit's
/// store write is the authoritative judge: the invocation answers `429`, none of its writes
/// persist, and the counts stay exact.
async fn h6_a_creation_landing_before_the_commit_is_refused_at_the_commit() {
    let Some(runner) = have_runner() else { return };
    for atomic in [false, true] {
        for b in backends(Some(2)) {
            let n = format!("{} atomic={atomic}", b.name);
            let spy = Spy::new(b.store.clone());
            let st = plain(spy.clone(), Cfg::PLAIN.atomic(atomic), Some(&runner));
            let t = tag();
            let alice = who(&t, "alice");
            let r = deploy_js(&st, &alice, &format!("verb={t}/{{id}}:mk&kind=action&exec=public"), BOUND_SET).await;
            assert_eq!(r.status, StatusCode::CREATED, "[{n}] {}", r.text);
            let (held, target, intruder) = (format!("{t}/held"), format!("{t}/7"), format!("{t}/intruder"));
            seed(&st, &held, &alice);

            // Control: with room, the same invocation creates (the call-time check passes at 1 of 2).
            let r = invoke(&st, Some(&alice), &format!("{t}/6:mk")).await;
            assert_eq!(r.status, StatusCode::OK, "[{n}] control: a creation with room: {}", r.text);
            delete(&st, &alice, &format!("{t}/6")).await;
            assert_eq!(count(&st, &alice), 1, "[{n}] control: back to one object");

            let inner = b.store.clone();
            let a2 = alice.clone();
            let path = intruder.clone();
            spy.before_write_of(
                &target,
                Box::new(move || {
                    let m = BTreeMap::from([
                        ("k".to_string(), serde_json::Value::from("v".to_string())),
                        ("$owner".to_string(), serde_json::Value::from(a2)),
                    ]);
                    inner.put_attrs(&path, &m).expect("the intruding creation fits");
                }),
            );
            let r = invoke(&st, Some(&alice), &format!("{t}/7:mk")).await;
            assert_eq!(
                spy.fired.load(Ordering::SeqCst),
                1,
                "[{n}] the intruding creation landed before the commit (else this is vacuous)"
            );
            assert!(exists(&st, &intruder), "[{n}] the intruder is stored");
            assert_quota(&r, &format!("[{n}] the commit's refusal"));
            assert!(!exists(&st, &target), "[{n}] none of the invocation's writes persist");
            assert_exact(&st, &alice, &[held, target, intruder], 2, &format!("[{n}]"));
        }
    }
}

/// The same race as h6, driven through a NATIVE verb: its commit takes the same refusal, so the
/// invocation answers `429` and none of its writes persist.
async fn h6b_a_creation_landing_before_a_native_verbs_commit_is_refused_at_the_commit() {
    for atomic in [false, true] {
        for b in backends(Some(2)) {
            let n = format!("{} atomic={atomic}", b.name);
            let spy = Spy::new(b.store.clone());
            let t = tag();
            let alice = who(&t, "alice");
            let mut spec = crate::wasm_exec::NativeVerbSpec::new(
                crate::wasm_exec::VerbKind::Action,
                crate::policy::Policy {
                    owner: alice.clone(),
                    read: vec![crate::policy::Subject::Public],
                    execute: vec![crate::policy::Subject::Public],
                    write: vec![crate::policy::Subject::Owner],
                },
            );
            spec.granted_data = true;
            let route = format!("{t}/{{id}}:mk");
            let st = state_with(spy.clone(), Cfg::PLAIN.atomic(atomic), None, Arc::new(Vault::default()), |exec| {
                exec.register_native_verb(
                    &route,
                    spec,
                    Arc::new(|ctx| {
                        ctx.set("k", "v")?;
                        Ok(Vec::new())
                    }),
                );
            });
            let (held, target, intruder) = (format!("{t}/held"), format!("{t}/7"), format!("{t}/intruder"));
            seed(&st, &held, &alice);
            let inner = b.store.clone();
            let a2 = alice.clone();
            let path = intruder.clone();
            spy.before_write_of(
                &target,
                Box::new(move || {
                    let m = BTreeMap::from([
                        ("k".to_string(), serde_json::Value::from("v".to_string())),
                        ("$owner".to_string(), serde_json::Value::from(a2)),
                    ]);
                    inner.put_attrs(&path, &m).expect("the intruding creation fits");
                }),
            );
            let r = invoke(&st, Some(&alice), &format!("{t}/7:mk")).await;
            assert_eq!(
                spy.fired.load(Ordering::SeqCst),
                1,
                "[{n}] the intruding creation landed before the commit (else this is vacuous)"
            );
            assert!(exists(&st, &intruder), "[{n}] the intruder is stored");
            assert_quota(&r, &format!("[{n}] the native commit's refusal"));
            assert!(!exists(&st, &target), "[{n}] none of the invocation's writes persist");
            assert_exact(&st, &alice, &[held, target, intruder], 2, &format!("[{n}]"));
        }
    }
}

/// Without atomic buffering the bound object's create is still staged until the commit, so a
/// foreign creation in the same invocation counts it: at one held and a cap of two, the bound
/// create takes the last slot and the foreign create is refused.
async fn h5b_a_synchronous_foreign_create_counts_the_staged_bound_create() {
    let Some(runner) = have_runner() else { return };
    for b in backends(Some(2)) {
        let n = b.name;
        let st = plain(b.store.clone(), Cfg::PLAIN, Some(&runner));
        let t = tag();
        let alice = who(&t, "alice");
        let (held, bound, foreign) = (format!("{t}/held"), format!("{t}/9"), format!("{t}/foreign"));
        let src = format!(
            r#"function invoke(i){{ obj.set("k","v"); try {{ obj.setAt("{foreign}","k","v"); return "no-error"; }} catch(e){{ return String(e && e.message).indexOf("quota") >= 0 ? "quota" : String(e && e.message); }} }}"#
        );
        let r = deploy_js(&st, &alice, &format!("verb={t}/{{id}}:mk&kind=action&exec=public&object=allow"), &src).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] {}", r.text);
        seed(&st, &held, &alice);
        let r = invoke(&st, Some(&alice), &format!("{bound}:mk")).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] the invocation succeeds: {}", r.text);
        assert!(r.text.contains("quota"), "[{n}] the foreign create saw the code quota: {}", r.text);
        assert!(exists(&st, &bound), "[{n}] the bound object is stored");
        assert!(!exists(&st, &foreign), "[{n}] the foreign object is absent");
        assert_exact(&st, &alice, &[held, bound], 2, &format!("[{n}]"));
    }
}

/// `run(ops)` runs the operations and answers what each one saw: `["set"]`, `["rm"]`, `["at", path, name?]`,
/// `["swap", path, name?]`, `["del", path]`, `["remove-at", path, name]`, `["remove-bytes-at", path]`, or
/// `["call", route, [operations]]`, which answers with the callee's list. `["try", …]` is a call that answers
/// `failed` when the callee raises; `["must", …]` is a call whose failure raises here too, as `["fail"]` does.
/// The property name defaults to `k`.
macro_rules! ops_run {
    () => {
        r#"function run(ops){
    return ops.map(function(op){
        try {
            if (op[0] === "set") obj.set("k","v");
            else if (op[0] === "rm") obj.remove("k");
            else if (op[0] === "at") obj.setAt(op[1],op[2] || "k","v");
            else if (op[0] === "del") obj.deleteAt(op[1]);
            else if (op[0] === "swap") obj.setAtIf(op[1],op[2] || "k","v",undefined);
            else if (op[0] === "remove-at") obj.removeAt(op[1],op[2]);
            else if (op[0] === "remove-bytes-at") obj.removeBytesAt(op[1]);
            else if (op[0] === "call" || op[0] === "must") return JSON.parse(compose(op[1], JSON.stringify(op[2])));
            else if (op[0] === "try") { try { compose(op[1], JSON.stringify(op[2])); } catch(e) { return "failed"; } }
            else if (op[0] === "fail") throw new Error("asked to fail");
            else return "unknown operation";
            return "ok";
        } catch(e) { if (op[0] === "fail" || op[0] === "must") throw e; var m = String(e && e.message); return m.indexOf("quota") >= 0 ? "quota" : m; }
    });
}"#
    };
}
const OPS_RUN: &str = ops_run!();
/// The operations in the input, run by a verb.
const OPS: &str = concat!(ops_run!(), r#" function invoke(i){ return JSON.stringify(run(JSON.parse(i))); }"#);

/// A composed verb's creation counts the creations the frames above it hold for the same owner, so the refusal
/// is at the callee's call and the callers' objects are still stored. In each case `$t` is the case's own prefix,
/// `:run` runs as the caller and `:own` as alice.
async fn h5c_a_composed_creation_counts_the_pending_creations_of_the_frames_above() {
    struct Case {
        what: &'static str,
        cap: u64,
        /// Who invokes, at which route, with which operations.
        by: &'static str,
        root: &'static str,
        ops: Value,
        /// What each operation answered, or the code of a call that its held write ended.
        saw: Value,
        /// The paths stored afterwards and their owners.
        stored: &'static [(&'static str, &'static str)],
    }
    let Some(runner) = have_runner() else { return };
    let cases = || {
        vec![
            Case {
                what: "a child's set-at",
                cap: 1,
                by: "alice",
                root: "a:run",
                ops: serde_json::json!([["set"], ["call", "$t/b:run", [["at", "$t/x"]]]]),
                saw: serde_json::json!(["ok", ["quota"]]),
                stored: &[("a", "alice")],
            },
            Case {
                what: "a child's swap",
                cap: 1,
                by: "alice",
                root: "a:run",
                ops: serde_json::json!([["set"], ["call", "$t/b:run", [["swap", "$t/x"]]]]),
                saw: serde_json::json!(["ok", ["quota"]]),
                stored: &[("a", "alice")],
            },
            Case {
                what: "a child's set of its own bound object",
                cap: 1,
                by: "alice",
                root: "a:run",
                ops: serde_json::json!([["set"], ["call", "$t/b:run", [["set"]]]]),
                saw: serde_json::json!(["ok", ["quota"]]),
                stored: &[("a", "alice")],
            },
            Case {
                what: "a caller's foreign creation",
                cap: 1,
                by: "alice",
                root: "a:run",
                ops: serde_json::json!([["at", "$t/y"], ["call", "$t/b:run", [["at", "$t/x"]]]]),
                saw: serde_json::json!(["ok", ["quota"]]),
                stored: &[("y", "alice")],
            },
            Case {
                what: "a grandchild under a frame with nothing pending",
                cap: 1,
                by: "alice",
                root: "a:run",
                ops: serde_json::json!([["set"], ["call", "$t/b:run", [["call", "$t/c:run", [["at", "$t/x"]]]]]]),
                saw: serde_json::json!(["ok", [["quota"]]]),
                stored: &[("a", "alice")],
            },
            Case {
                what: "every frame above counts",
                cap: 2,
                by: "alice",
                root: "a:run",
                ops: serde_json::json!([
                    ["set"],
                    ["call", "$t/b:run", [["set"], ["call", "$t/c:run", [["at", "$t/x"]]]]]
                ]),
                saw: serde_json::json!(["ok", ["ok", ["quota"]]]),
                stored: &[("a", "alice"), ("b", "alice")],
            },
            Case {
                what: "control: a slot for each",
                cap: 2,
                by: "alice",
                root: "a:run",
                ops: serde_json::json!([["set"], ["call", "$t/b:run", [["at", "$t/x"]]]]),
                saw: serde_json::json!(["ok", ["ok"]]),
                stored: &[("a", "alice"), ("x", "alice")],
            },
            Case {
                what: "a child writing the object its caller creates takes no second slot",
                cap: 1,
                by: "alice",
                root: "a:run",
                ops: serde_json::json!([["set"], ["call", "$t/b:run", [["at", "$t/a"]]]]),
                saw: serde_json::json!(["ok", ["ok"]]),
                stored: &[("a", "alice")],
            },
            Case {
                what: "a creation a child stored is not counted again",
                cap: 2,
                by: "alice",
                root: "a:run",
                ops: serde_json::json!([["set"], ["call", "$t/b:run", [["at", "$t/a"]]], ["at", "$t/x"]]),
                saw: serde_json::json!(["ok", ["ok"], "ok"]),
                stored: &[("a", "alice"), ("x", "alice")],
            },
            Case {
                what: "a creation a child stored and another deleted is pending again",
                cap: 1,
                by: "alice",
                root: "a:run",
                ops: serde_json::json!([
                    ["set"],
                    ["call", "$t/b:run", [["at", "$t/a"]]],
                    ["call", "$t/b:run", [["del", "$t/a"]]],
                    ["at", "$t/x"]
                ]),
                saw: serde_json::json!(["ok", ["ok"], ["ok"], "quota"]),
                stored: &[("a", "alice")],
            },
            Case {
                what: "a child that stored its caller's object before the caller wrote it",
                cap: 2,
                by: "alice",
                root: "a:run",
                ops: serde_json::json!([
                    ["call", "$t/b:run", [["at", "$t/a"]]],
                    ["set"],
                    ["call", "$t/c:run", [["at", "$t/x"]]]
                ]),
                saw: serde_json::json!([["ok"], "ok", ["ok"]]),
                stored: &[("a", "alice"), ("x", "alice")],
            },
            Case {
                what: "the same, and the caller creates the second object",
                cap: 2,
                by: "alice",
                root: "a:run",
                ops: serde_json::json!([["call", "$t/b:run", [["at", "$t/a"]]], ["set"], ["at", "$t/x"]]),
                saw: serde_json::json!([["ok"], "ok", "ok"]),
                stored: &[("a", "alice"), ("x", "alice")],
            },
            Case {
                what: "a creation deleted and stored again below one frame",
                cap: 2,
                by: "alice",
                root: "a:run",
                ops: serde_json::json!([
                    ["set"],
                    ["call", "$t/b:run", [["at", "$t/a"]]],
                    ["call", "$t/c:run", [["del", "$t/a"], ["call", "$t/b:run", [["at", "$t/a"]]]]],
                    ["call", "$t/d:run", [["at", "$t/x"]]]
                ]),
                saw: serde_json::json!(["ok", ["ok"], ["ok", ["ok"]], ["ok"]]),
                stored: &[("a", "alice"), ("x", "alice")],
            },
            Case {
                what: "a held creation taken back after a frame below stored it",
                cap: 2,
                by: "alice",
                root: "a:run",
                ops: serde_json::json!([
                    ["set"],
                    ["call", "$t/c:run", [["at", "$t/a"], ["call", "$t/b:run", [["at", "$t/a"]]], ["del", "$t/a"]]],
                    ["call", "$t/d:run", [["at", "$t/x"]]]
                ]),
                saw: serde_json::json!(["ok", ["ok", ["ok"], "ok"], ["ok"]]),
                stored: &[("a", "alice"), ("x", "alice")],
            },
            Case {
                what: "a failed child's creation is not pending",
                cap: 2,
                by: "alice",
                root: "a:run",
                ops: serde_json::json!([
                    ["set"],
                    ["try", "$t/b:run", [["set"], ["fail"]]],
                    ["call", "$t/c:run", [["at", "$t/x"]]]
                ]),
                saw: serde_json::json!(["ok", "failed", ["ok"]]),
                stored: &[("a", "alice"), ("x", "alice")],
            },
            Case {
                what: "a creation of a child that a declared property's refusal ended is not pending",
                cap: 2,
                by: "alice",
                root: "a:run",
                // The child holds its creation across a composed call and catches the refusal.
                ops: serde_json::json!([
                    ["set"],
                    ["try", "$t/b:run", [["set"], ["call", "$t/c:run", []], ["at", "$t/b", "locked"]]],
                    ["call", "$t/d:run", [["at", "$t/x"]]]
                ]),
                saw: serde_json::json!(["ok", "failed", ["ok"]]),
                stored: &[("a", "alice"), ("x", "alice")],
            },
            Case {
                what: "a creation the caller took back is not pending",
                cap: 1,
                by: "alice",
                root: "a:run",
                ops: serde_json::json!([["set"], ["rm"], ["call", "$t/b:run", [["at", "$t/x"]]]]),
                saw: serde_json::json!(["ok", "ok", ["ok"]]),
                stored: &[("x", "alice")],
            },
            Case {
                what: "a child that runs as another owner has that owner's count",
                cap: 1,
                by: "bob",
                root: "a:run",
                ops: serde_json::json!([["set"], ["call", "$t/b:own", [["at", "$t/x"]]]]),
                saw: serde_json::json!(["ok", ["ok"]]),
                stored: &[("a", "bob"), ("x", "alice")],
            },
            Case {
                what: "a caller's object that another owner's child stored is no creation any more",
                cap: 1,
                by: "bob",
                root: "a:run",
                ops: serde_json::json!([
                    ["set"],
                    ["call", "$t/b:own", [["at", "$t/a"]]],
                    ["call", "$t/c:run", [["at", "$t/x"]]]
                ]),
                // The caller may not read alice's object, so its held `set` answers as at an empty path.
                saw: "quota".into(),
                stored: &[("a", "alice"), ("x", "bob")],
            },
            Case {
                what: "a caller's object that its own child stored is no creation any more",
                cap: 1,
                by: "bob",
                root: "a:run",
                ops: serde_json::json!([
                    ["set"],
                    ["call", "$t/b:run", [["at", "$t/a", "j"]]],
                    ["call", "$t/c:run", [["at", "$t/x"]]]
                ]),
                saw: serde_json::json!(["ok", ["ok"], ["quota"]]),
                stored: &[("a", "bob")],
            },
            Case {
                what: "a child below a switch counts the switched frame's creation",
                cap: 1,
                by: "bob",
                root: "a:own",
                ops: serde_json::json!([["set"], ["call", "$t/b:run", [["at", "$t/x"]]]]),
                saw: serde_json::json!(["ok", ["quota"]]),
                stored: &[("a", "alice")],
            },
        ]
    };
    for atomic in [false, true] {
        // An atomic invocation refuses every swap.
        for case in cases().into_iter().filter(|c| !(atomic && c.ops.to_string().contains("swap"))) {
            for b in backends(Some(case.cap)) {
                let n = format!("{} atomic={atomic}: {}", b.name, case.what);
                let st = plain(b.store.clone(), Cfg::PLAIN.atomic(atomic), Some(&runner));
                let t = tag();
                for (verb, more) in [("run", ""), ("own", "&runs_as=owner")] {
                    let query =
                        format!("verb={t}/{{id}}:{verb}&kind=action&exec=public&object=allow&calls=*:run,*:own{more}");
                    let r = deploy_js(&st, &who(&t, "alice"), &query, OPS).await;
                    assert_eq!(r.status, StatusCode::CREATED, "[{n}] deploy {verb}: {}", r.text);
                }
                let props =
                    r#"{"dataProperties":[{"name":"locked","acl":{"read":["public"],"write":["sub:nobody"]}}]}"#;
                let uri = format!("/act/{t}/%7Bid%7D:run/props");
                let r = req(&st, "PUT", &uri, Some(&who(&t, "alice")), Some("application/json"), props).await;
                assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] declare: {}", r.text);
                let ops = case.ops.to_string().replace("$t", &t);
                let uri = format!("/act/{t}/{}", case.root);
                let r = req(&st, "POST", &uri, Some(&who(&t, case.by)), Some("text/plain"), &ops).await;
                if case.saw.is_string() {
                    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "[{n}] the held write is refused: {}", r.text);
                    assert_eq!(r.json["restact_code"], case.saw, "[{n}] {}", r.text);
                } else {
                    assert_eq!(r.status, StatusCode::OK, "[{n}] the callers' commits are admitted: {}", r.text);
                    assert_eq!(r.json, case.saw, "[{n}] what each call saw: {}", r.text);
                }
                for p in ["a", "b", "c", "x", "y"] {
                    let want = case.stored.iter().find(|(q, _)| *q == p).map(|(_, o)| who(&t, o));
                    assert_eq!(owner_of(&st, &format!("{t}/{p}")), want, "[{n}] the owner of {p}");
                }
                for o in ["alice", "bob"] {
                    let want = case.stored.iter().filter(|(_, q)| *q == o).count() as u64;
                    assert_eq!(count(&st, &who(&t, o)), want, "[{n}] {o}'s count");
                }
            }
        }
    }
}

/// The callers' pending creations count toward a hidden object's answer as toward an empty path's.
async fn h5d_a_hidden_object_answers_a_composed_creation_like_an_empty_path() {
    let Some(runner) = have_runner() else { return };
    for atomic in [false, true] {
        for b in backends(Some(1)) {
            let n = format!("{} atomic={atomic}", b.name);
            let st = plain(b.store.clone(), Cfg::PLAIN.atomic(atomic), Some(&runner));
            let t = tag();
            let (alice, bob) = (who(&t, "alice"), who(&t, "bob"));
            let private = BTreeMap::from([
                ("k".to_string(), Value::from("v")),
                ("$owner".to_string(), Value::from(bob.clone())),
                (
                    "$policy".to_string(),
                    Value::from(r#"{"read":["owner"],"write":["owner"],"delete":["owner"],"inherit":false}"#),
                ),
            ]);
            st.store.put_attrs(&format!("{t}/hidden"), &private).expect("seed the hidden object");
            let query = format!("verb={t}/{{id}}:run&kind=action&exec=public&object=allow&calls=*:run");
            let r = deploy_js(&st, &alice, &query, OPS).await;
            assert_eq!(r.status, StatusCode::CREATED, "[{n}] deploy: {}", r.text);
            // An atomic invocation refuses every swap.
            let kinds: &[&str] = if atomic { &["at"] } else { &["at", "swap"] };
            for kind in kinds {
                let ops =
                    format!(r#"[["set"],["call","{t}/b:run",[["{kind}","{t}/hidden"],["{kind}","{t}/x"]]],["rm"]]"#);
                let r = req(&st, "POST", &format!("/act/{t}/a:run"), Some(&alice), Some("text/plain"), &ops).await;
                assert_eq!(r.status, StatusCode::OK, "[{n}] {kind}: {}", r.text);
                assert_eq!(r.json, serde_json::json!(["ok", ["quota", "quota"], "ok"]), "[{n}] {kind}: {}", r.text);
            }
            // The child's own bound object, hidden or absent.
            for bound in ["hidden", "x"] {
                let ops = format!(r#"[["set"],["call","{t}/{bound}:run",[["set"]]],["rm"]]"#);
                let r = req(&st, "POST", &format!("/act/{t}/a:run"), Some(&alice), Some("text/plain"), &ops).await;
                assert_eq!(r.status, StatusCode::OK, "[{n}] bound {bound}: {}", r.text);
                assert_eq!(r.json, serde_json::json!(["ok", ["quota"], "ok"]), "[{n}] bound {bound}: {}", r.text);
            }
            assert_eq!(owner_of(&st, &format!("{t}/hidden")), Some(bob), "[{n}] the hidden object is untouched");
        }
    }
}

/// A held write that a readable object refuses at the commit is no creation: a caller at the cap gets the object's
/// refusal and not the count's.
async fn h5d_a_readable_objects_refusal_at_commit_is_no_count_refusal() {
    let Some(runner) = have_runner() else { return };
    for atomic in [false, true] {
        for b in backends(Some(1)) {
            let n = format!("{} atomic={atomic}", b.name);
            let st = plain(b.store.clone(), Cfg::PLAIN.atomic(atomic), Some(&runner));
            let t = tag();
            let (alice, bob) = (who(&t, "alice"), who(&t, "bob"));
            let row = BTreeMap::from([
                ("k".to_string(), Value::from("old")),
                ("editor".to_string(), Value::from(bob.clone())),
                ("$owner".to_string(), Value::from(alice.clone())),
                (
                    "$policy".to_string(),
                    Value::from(r#"{"read":["public"],"write":["owner","prop:editor"],"delete":["owner"]}"#),
                ),
            ]);
            st.store.put_attrs(&format!("{t}/a"), &row).expect("seed");
            for (verb, more) in [("run", ""), ("own", "&runs_as=owner")] {
                let query =
                    format!("verb={t}/{{id}}:{verb}&kind=action&exec=public&object=allow&calls=*:run,*:own{more}");
                let r = deploy_js(&st, &alice, &query, OPS).await;
                assert_eq!(r.status, StatusCode::CREATED, "[{n}] deploy {verb}: {}", r.text);
            }
            // Alice's child takes the caller out of `editor`; the caller's own then fills the caller's count.
            let ops = format!(
                r#"[["set"],["call","{t}/b:own",[["at","{t}/a","editor"]]],["call","{t}/c:run",[["at","{t}/x"]]]]"#
            );
            let r = req(&st, "POST", &format!("/act/{t}/a:run"), Some(&bob), Some("text/plain"), &ops).await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "[{n}] {}", r.text);
            assert_eq!(r.json["restact_code"], "forbidden", "[{n}] {}", r.text);
            let left = st.store.get_attrs(&format!("{t}/a")).expect("read the object");
            assert_eq!((&left["k"], &left["editor"]), (&Value::from("old"), &Value::from("v")), "[{n}] the object");
            assert_eq!(owner_of(&st, &format!("{t}/x")), Some(bob), "[{n}] the caller is at the cap");
        }
    }
}

// ---- the count across a lifecycle hook -----------------------------------------------------

/// What a deployed hook runs: fixed operations, recording what each saw in `$t/<mark>` when one is named, or
/// its own source.
enum HookSrc {
    Ops(Value, Option<&'static str>),
    Js(&'static str),
}

/// A lifecycle hook at `$t/<at>/{id}:<event>`, deployed by `by`.
struct Hook {
    by: &'static str,
    at: &'static str,
    event: &'static str,
    src: HookSrc,
}

fn on(event: &'static str, ops: Value, mark: &'static str) -> Hook {
    Hook { by: "alice", at: "h", event, src: HookSrc::Ops(ops, Some(mark)) }
}

/// Deletes the object it was fired for when that object has no `k`, and records only that: the caller's commit
/// stores the object again and fires the hook a second time.
const DELETE_UNLESS_K: &str = r#"function invoke(i){ if (obj.get("k") == null) { obj.delete(); obj.setAt("$t/mark","r",JSON.stringify("deleted")); } return "ok"; }"#;

struct HookCase {
    what: &'static str,
    levels: &'static [bool],
    cap: u64,
    by: &'static str,
    root: &'static str,
    ops: Value,
    saw: Value,
    hooks: Vec<Hook>,
    /// Objects stored before the call, with their owners.
    seeded: &'static [(&'static str, &'static str)],
    /// An object holding a binary value before the call, stored by alice.
    blob: Option<&'static str>,
    /// Every path stored afterwards, with its owner.
    stored: &'static [(&'static str, &'static str)],
    /// What each hook recorded; `null` for a mark that must stay unwritten. A mark that is not seeded is
    /// carol's, so it takes no slot of the callers'.
    marks: Vec<(&'static str, Value)>,
    /// Properties that must be present (`true`) or absent afterwards.
    props: &'static [(&'static str, &'static str, bool)],
    /// A path only the hook reads, which shows the hook ran when nothing it did is stored.
    hook_reads: Option<&'static str>,
}

impl HookCase {
    fn new(what: &'static str, cap: u64, ops: Value, saw: Value) -> Self {
        HookCase {
            what,
            levels: &[false],
            cap,
            by: "alice",
            root: "a:run",
            ops,
            saw,
            hooks: Vec::new(),
            seeded: &[],
            blob: None,
            stored: &[],
            marks: Vec::new(),
            props: &[],
            hook_reads: None,
        }
    }
}

const HOOK_PATHS: &[&str] = &["a", "b", "c", "x", "y", "z", "p", "m", "h/1", "g/1", "hidden"];

async fn deploy_run_and_own(st: &Arc<AppState>, t: &str, n: &str) {
    for (at, verb, more) in [("", "run", ""), ("h/", "run", ""), ("g/", "run", ""), ("", "own", "&runs_as=owner")] {
        let query = format!("verb={t}/{at}{{id}}:{verb}&kind=action&exec=public&object=allow&calls=*:run,*:own{more}");
        let r = deploy_js(st, &who(t, "alice"), &query, OPS).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] deploy {at}{verb}: {}", r.text);
    }
}

async fn deploy_hook(st: &Arc<AppState>, t: &str, n: &str, hook: &Hook) {
    let src = match &hook.src {
        HookSrc::Js(src) => (*src).to_string(),
        HookSrc::Ops(ops, mark) => {
            let record = mark.map(|m| format!(r#"obj.setAt("$t/{m}","r",JSON.stringify(saw));"#)).unwrap_or_default();
            format!(r#"{OPS_RUN} function invoke(i){{ var saw = run({ops}); {record} return "ok"; }}"#)
        }
    };
    let query = format!("verb={t}/{}/{{id}}:{}&kind=action&object=allow&calls=*:run", hook.at, hook.event);
    let r = deploy_js(st, &who(t, hook.by), &query, &src.replace("$t", t)).await;
    assert_eq!(r.status, StatusCode::CREATED, "[{n}] deploy {} at {}: {}", hook.event, hook.at, r.text);
}

/// A stored object with the properties `k` and `j`; `hidden` is readable and writable by its owner only.
fn seed_for_hook(st: &Arc<AppState>, t: &str, path: &str, owner: &str) {
    let mut m = BTreeMap::from([
        ("k".to_string(), Value::from("v")),
        ("j".to_string(), Value::from("v")),
        ("$owner".to_string(), Value::from(who(t, owner))),
    ]);
    if path == "hidden" {
        let policy = r#"{"read":["owner"],"write":["owner"],"delete":["owner"],"inherit":false}"#;
        m.insert("$policy".to_string(), Value::from(policy));
    }
    st.store.put_attrs(&format!("{t}/{path}"), &m).expect("seed");
}

/// A mark of carol's that any hook may write.
fn seed_mark(st: &Arc<AppState>, t: &str, mark: &str) {
    let m = BTreeMap::from([
        ("$owner".to_string(), Value::from(who(t, "carol"))),
        ("$policy".to_string(), Value::from(r#"{"read":["public"],"write":["public"],"delete":["owner"]}"#)),
    ]);
    st.store.put_attrs(&format!("{t}/{mark}"), &m).expect("seed the mark");
}

fn recorded(st: &Arc<AppState>, path: &str) -> Value {
    let attrs = st.store.get_attrs(path).expect("get_attrs");
    attrs.str_of("r").map(|s| serde_json::from_str(s).expect("a recorded JSON value")).unwrap_or(Value::Null)
}

/// The count, the owner of every path, the marks and the properties a case leaves behind.
#[track_caller]
fn assert_left(st: &Arc<AppState>, t: &str, case: &HookCase, n: &str) {
    for p in HOOK_PATHS {
        let want = case.stored.iter().find(|(q, _)| q == p).map(|(_, o)| who(t, o));
        assert_eq!(owner_of(st, &format!("{t}/{p}")), want, "[{n}] the owner of {p}");
    }
    for o in ["alice", "bob"] {
        let want = case.stored.iter().filter(|(_, q)| *q == o).count() as u64;
        assert_eq!(count(st, &who(t, o)), want, "[{n}] {o}'s count");
    }
    for (mark, want) in &case.marks {
        assert_eq!(&recorded(st, &format!("{t}/{mark}")), want, "[{n}] what the hook recorded in {mark}");
    }
    for (path, prop, present) in case.props {
        let attrs = st.store.get_attrs(&format!("{t}/{path}")).expect("get_attrs");
        assert_eq!(attrs.contains_key(*prop), *present, "[{n}] {path} holds {prop}");
    }
}

async fn run_hook_case(case: &HookCase, b: &Be, atomic: bool, runner: &str) {
    let n = format!("{} atomic={atomic}: {}", b.name, case.what);
    let spy = Spy::new(b.store.clone());
    let store: Arc<dyn Store> = if case.hook_reads.is_some() { spy.clone() } else { b.store.clone() };
    let st = plain(store, Cfg::PLAIN.atomic(atomic), Some(runner));
    let t = tag();
    // A hook runs only for an object its registrant may read, whoever created it.
    for folder in ["h", "g"] {
        let open = r#"{"read":["public"],"write":["public"],"delete":["owner"],"inherit":["read"]}"#;
        let m = BTreeMap::from([("$policy".to_string(), Value::from(open))]);
        st.store.put_attrs(&format!("{t}/{folder}"), &m).expect("seed the folder");
    }
    for (path, owner) in case.seeded {
        seed_for_hook(&st, &t, path, owner);
    }
    for (mark, _) in &case.marks {
        if !case.seeded.iter().any(|(p, _)| p == mark) {
            seed_mark(&st, &t, mark);
        }
    }
    if let Some(path) = case.blob {
        assert_created(&put_blob(&st, &who(&t, "alice"), &format!("{t}/{path}")).await, &format!("[{n}] the blob"));
        assert!(st.store.get_attrs(&format!("{t}/{path}")).expect("get_attrs").contains_key("$blob"), "[{n}]");
    }
    deploy_run_and_own(&st, &t, &n).await;
    for hook in &case.hooks {
        deploy_hook(&st, &t, &n, hook).await;
    }
    spy.reads.lock().unwrap().clear();
    let ops = case.ops.to_string().replace("$t", &t);
    let uri = format!("/act/{t}/{}", case.root);
    let r = req(&st, "POST", &uri, Some(&who(&t, case.by)), Some("text/plain"), &ops).await;
    assert_eq!(r.status, StatusCode::OK, "[{n}] the invocation is admitted: {}", r.text);
    assert_eq!(r.json, case.saw, "[{n}] what each call saw: {}", r.text);
    if let Some(p) = case.hook_reads {
        let path = format!("{t}/{p}");
        assert!(spy.reads.lock().unwrap().contains(&path), "[{n}] the hook never reached {p}");
    }
    assert_left(&st, &t, case, &n);
}

fn hook_cases() -> Vec<HookCase> {
    use serde_json::json;
    let set_then_child = || json!([["set"], ["at", "$t/h/1"]]);
    let at_x = |mark| on("onCreate", json!([["at", "$t/x"]]), mark);
    vec![
        HookCase {
            hooks: vec![at_x("mark")],
            stored: &[("a", "alice"), ("h/1", "alice")],
            marks: vec![("mark", json!(["quota"]))],
            ..HookCase::new("a set-at hook counts the caller's creation", 2, set_then_child(), json!(["ok", "ok"]))
        },
        HookCase {
            hooks: vec![at_x("mark")],
            stored: &[("a", "alice"), ("h/1", "alice")],
            marks: vec![("mark", json!(["quota"]))],
            ..HookCase::new(
                "a swap's hook counts the caller's creation",
                2,
                json!([["set"], ["swap", "$t/h/1"]]),
                json!(["ok", "ok"]),
            )
        },
        HookCase {
            hooks: vec![at_x("mark")],
            stored: &[("a", "alice"), ("h/1", "alice"), ("x", "alice")],
            marks: vec![("mark", json!(["ok"]))],
            ..HookCase::new("control: a slot for the hook too", 3, set_then_child(), json!(["ok", "ok"]))
        },
        HookCase {
            seeded: &[("y", "bob")],
            hooks: vec![Hook { by: "bob", ..at_x("mark") }],
            stored: &[("a", "alice"), ("h/1", "alice"), ("x", "bob"), ("y", "bob")],
            marks: vec![("mark", json!(["ok"]))],
            ..HookCase::new("control: another owner's hook has its own count", 2, set_then_child(), json!(["ok", "ok"]))
        },
        HookCase {
            seeded: &[("m", "alice")],
            hooks: vec![at_x("m")],
            stored: &[("a", "alice"), ("h/1", "alice"), ("m", "alice")],
            marks: vec![("m", json!(["quota"]))],
            ..HookCase::new("the hook is refused at its call", 3, set_then_child(), json!(["ok", "ok"]))
        },
        HookCase {
            root: "h/1:run",
            hooks: vec![Hook { by: "alice", at: "h", event: "onCreate", src: HookSrc::Js(DELETE_UNLESS_K) }],
            stored: &[("h/1", "alice")],
            marks: vec![("mark", json!("deleted"))],
            props: &[("h/1", "k", true)],
            ..HookCase::new(
                "a hook's delete of the caller's object makes it pending again",
                1,
                json!([["set"], ["swap", "$t/h/1", "m"], ["at", "$t/x"]]),
                json!(["ok", "ok", "quota"]),
            )
        },
        HookCase {
            root: "h/1:run",
            hooks: vec![Hook { by: "alice", at: "h", event: "onCreate", src: HookSrc::Js(DELETE_UNLESS_K) }],
            stored: &[("h/1", "alice")],
            marks: vec![("mark", json!("deleted"))],
            props: &[("h/1", "k", true)],
            ..HookCase::new(
                "a hook's delete after a child's write makes it pending again",
                1,
                json!([["set"], ["call", "$t/b:run", [["at", "$t/h/1", "m"]]], ["at", "$t/x"]]),
                json!(["ok", ["ok"], "quota"]),
            )
        },
        HookCase {
            root: "h/1:run",
            hooks: vec![at_x("mark")],
            stored: &[("h/1", "alice"), ("x", "alice")],
            marks: vec![("mark", json!(["ok"]))],
            ..HookCase::new(
                "control: a child storing the caller's object frees its slot for the hook",
                2,
                json!([["set"], ["call", "$t/b:run", [["at", "$t/h/1"]]]]),
                json!(["ok", ["ok"]]),
            )
        },
        HookCase {
            root: "h/1:run",
            hooks: vec![at_x("mark")],
            stored: &[("h/1", "alice"), ("x", "alice")],
            marks: vec![("mark", json!(["ok"]))],
            ..HookCase::new(
                "control: a swap storing the caller's object frees its slot for the hook",
                2,
                json!([["set"], ["swap", "$t/h/1", "m"]]),
                json!(["ok", "ok"]),
            )
        },
        HookCase {
            seeded: &[("a", "alice")],
            stored: &[("a", "alice")],
            ..HookCase::new(
                "an object a child deleted is pending again for its writer",
                1,
                json!([["set"], ["call", "$t/b:run", [["del", "$t/a"]]], ["at", "$t/x"]]),
                json!(["ok", ["ok"], "quota"]),
            )
        },
        HookCase {
            levels: &[false, true],
            root: "c:run",
            stored: &[("c", "alice"), ("x", "alice")],
            ..HookCase::new(
                "control: another verb's commit of the caller's own object frees its slot",
                2,
                json!([["set"], ["call", "$t/c:own", [["set"]]], ["at", "$t/x"]]),
                json!(["ok", ["ok"], "ok"]),
            )
        },
        HookCase {
            levels: &[true],
            root: "z:run",
            seeded: &[("a", "alice")],
            stored: &[("x", "alice")],
            ..HookCase::new(
                "a buffered write that would re-create what a child deleted is counted",
                1,
                json!([
                    ["remove-at", "$t/a", "j"],
                    ["call", "$t/b:run", [["del", "$t/a"]]],
                    ["call", "$t/c:run", [["at", "$t/x"]]],
                    ["at", "$t/a"]
                ]),
                json!(["ok", ["ok"], ["ok"], "quota"]),
            )
        },
        HookCase {
            seeded: &[("a", "alice"), ("h/1", "alice")],
            hooks: vec![on("onChange", json!([["del", "$t/a"]]), "mark")],
            stored: &[("h/1", "alice"), ("x", "alice")],
            marks: vec![("mark", json!(["ok"]))],
            ..HookCase::new(
                "a set that would re-create what a hook deleted is counted",
                2,
                json!([["at", "$t/h/1", "m"], ["at", "$t/x"], ["set"]]),
                json!(["ok", "ok", "quota"]),
            )
        },
        HookCase {
            hooks: vec![on("onCreate", json!([["at", "$t/g/1"]]), "mark"), Hook { at: "g", ..at_x("mark2") }],
            stored: &[("a", "alice"), ("h/1", "alice"), ("g/1", "alice")],
            marks: vec![("mark", json!(["ok"])), ("mark2", json!(["quota"]))],
            ..HookCase::new("a hook's hook counts the caller's creation", 3, set_then_child(), json!(["ok", "ok"]))
        },
        HookCase {
            levels: &[false, true],
            hooks: vec![at_x("mark")],
            stored: &[("a", "alice"), ("h/1", "alice")],
            marks: vec![("mark", json!(["quota"]))],
            ..HookCase::new(
                "the hook of a child's commit counts the caller's creation",
                2,
                json!([["set"], ["call", "$t/h/1:run", [["set"]]]]),
                json!(["ok", ["ok"]]),
            )
        },
        HookCase {
            levels: &[true],
            hooks: vec![
                on("onCreate", json!([["at", "$t/p"], ["call", "$t/g/1:run", [["set"]]]]), "mark"),
                Hook { at: "g", ..at_x("mark2") },
            ],
            stored: &[("a", "alice"), ("h/1", "alice"), ("p", "alice"), ("g/1", "alice")],
            marks: vec![("mark", json!(["ok", ["ok"]])), ("mark2", json!(["quota"]))],
            ..HookCase::new(
                "a hook below a hook counts both frames' buffered creations",
                4,
                json!([["set"], ["call", "$t/h/1:run", [["set"]]]]),
                json!(["ok", ["ok"]]),
            )
        },
        HookCase {
            levels: &[true],
            root: "z:run",
            hooks: vec![at_x("mark")],
            stored: &[("h/1", "alice"), ("z", "alice"), ("x", "alice")],
            marks: vec![("mark", json!(["ok"]))],
            ..HookCase::new(
                "control: a whole commit is stored before its first hook",
                3,
                json!([["set"], ["call", "$t/b:run", [["at", "$t/h/1"], ["at", "$t/z"]]]]),
                json!(["ok", ["ok", "ok"]]),
            )
        },
        HookCase {
            seeded: &[("h/1", "alice")],
            hooks: vec![on("onDelete", json!([["at", "$t/x"], ["at", "$t/y"]]), "mark")],
            stored: &[("a", "alice"), ("x", "alice")],
            marks: vec![("mark", json!(["ok", "quota"]))],
            ..HookCase::new(
                "a delete's hook has the freed slot and no more",
                2,
                json!([["set"], ["del", "$t/h/1"]]),
                json!(["ok", "ok"]),
            )
        },
        HookCase {
            seeded: &[("h/1", "alice")],
            hooks: vec![on("onChange", json!([["at", "$t/x"]]), "mark")],
            stored: &[("a", "alice"), ("h/1", "alice")],
            marks: vec![("mark", json!(["quota"]))],
            props: &[("h/1", "j", false)],
            ..HookCase::new(
                "a removal's hook counts the caller's creation",
                2,
                json!([["set"], ["remove-at", "$t/h/1", "j"]]),
                json!(["ok", "ok"]),
            )
        },
        HookCase {
            blob: Some("h/1"),
            hooks: vec![on("onChange", json!([["at", "$t/x"]]), "mark")],
            stored: &[("a", "alice"), ("h/1", "alice")],
            marks: vec![("mark", json!(["quota"]))],
            props: &[("h/1", "$blob", false)],
            ..HookCase::new(
                "a binary removal's hook counts the caller's creation",
                2,
                json!([["set"], ["remove-bytes-at", "$t/h/1"]]),
                json!(["ok", "ok"]),
            )
        },
        HookCase {
            hooks: vec![Hook { src: HookSrc::Ops(json!([["at", "$t/x"], ["fail"]]), None), ..at_x("unused") }],
            stored: &[("a", "alice"), ("h/1", "alice"), ("x", "alice")],
            ..HookCase::new(
                "control: what a failed hook stored stays counted",
                3,
                json!([["set"], ["at", "$t/h/1"], ["at", "$t/y"]]),
                json!(["ok", "ok", "quota"]),
            )
        },
        HookCase {
            levels: &[true],
            hooks: vec![Hook {
                src: HookSrc::Ops(json!([["at", "$t/p"], ["must", "$t/g/1:run", [["fail"]]]]), None),
                ..at_x("unused")
            }],
            stored: &[("a", "alice"), ("h/1", "alice"), ("y", "alice")],
            hook_reads: Some("p"),
            ..HookCase::new(
                "control: what a failed hook only buffered is not counted",
                3,
                json!([["set"], ["call", "$t/h/1:run", [["set"]]], ["at", "$t/y"]]),
                json!(["ok", ["ok"], "ok"]),
            )
        },
        HookCase {
            by: "bob",
            root: "a:own",
            hooks: vec![at_x("mark")],
            stored: &[("a", "alice"), ("h/1", "alice")],
            marks: vec![("mark", json!(["quota"]))],
            ..HookCase::new(
                "below an owner switch the owner's hook counts the owner's creation",
                2,
                set_then_child(),
                json!(["ok", "ok"]),
            )
        },
        HookCase {
            by: "bob",
            root: "a:own",
            hooks: vec![Hook { by: "bob", ..at_x("mark") }],
            stored: &[("a", "alice"), ("h/1", "alice"), ("x", "bob")],
            marks: vec![("mark", json!(["ok"]))],
            ..HookCase::new(
                "control: below an owner switch the invoker's hook has its own count",
                2,
                set_then_child(),
                json!(["ok", "ok"]),
            )
        },
        HookCase {
            seeded: &[("m", "alice"), ("hidden", "bob")],
            hooks: vec![on("onCreate", json!([["at", "$t/hidden"], ["at", "$t/x"]]), "m")],
            stored: &[("a", "alice"), ("h/1", "alice"), ("m", "alice"), ("hidden", "bob")],
            marks: vec![("m", json!(["quota", "quota"]))],
            ..HookCase::new(
                "a hidden object answers a hook like an empty path",
                3,
                set_then_child(),
                json!(["ok", "ok"]),
            )
        },
    ]
}

/// A hook's creations count the creations the invocation that fired it still holds for the hook's owner, and
/// what the hook stores or deletes counts for the invocation's later calls.
async fn h5e_a_hooks_creation_counts_the_pending_creations_of_the_invocation_that_fired_it() {
    let Some(runner) = have_runner() else { return };
    for atomic in [false, true] {
        for case in hook_cases().iter().filter(|c| c.levels.contains(&atomic)) {
            for b in backends(Some(case.cap)) {
                run_hook_case(case, &b, atomic, &runner).await;
            }
        }
    }
}

/// The same, fired by a binary write at the call; only a component can make one.
async fn h5e_a_binary_writes_hook_counts_the_pending_creations() {
    let Some(runner) = have_runner() else { return };
    let probe = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm");
    let Ok(wasm) = std::fs::read(probe) else {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "obj_probe.wasm");
        return;
    };
    let case = HookCase {
        stored: &[("a", "alice"), ("h/1", "alice")],
        marks: vec![("mark", serde_json::json!(["quota"]))],
        props: &[("h/1", "$blob", true)],
        ..HookCase::new("a set-bytes-at hook", 2, Value::Null, Value::Null)
    };
    for b in backends(Some(case.cap)) {
        let n = format!("{}: {}", b.name, case.what);
        let st = plain(b.store.clone(), Cfg::PLAIN, Some(&runner));
        let t = tag();
        let alice = who(&t, "alice");
        seed_mark(&st, &t, "mark");
        let deploy = Request::builder()
            .method("POST")
            .uri(format!("/act/modules?verb={t}/{{id}}:bin&kind=action&exec=public&object=allow&wall_ms=30000"))
            .header(header::AUTHORIZATION, format!("Bearer {}", token(&alice)))
            .header(header::CONTENT_TYPE, "application/wasm")
            .body(Body::from(wasm.clone()))
            .expect("request");
        let r = respond(&st, deploy).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] deploy obj-probe: {}", r.text);
        deploy_hook(&st, &t, &n, &on("onCreate", serde_json::json!([["at", "$t/x"]]), "mark")).await;
        let ops = format!("multi\nset k v\nsetbytesat {t}/h/1 text/plain raw");
        let r = req(&st, "POST", &format!("/act/{t}/a:bin"), Some(&alice), Some("text/plain"), &ops).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] the invocation is admitted: {}", r.text);
        assert_eq!(r.text, "ok\nok", "[{n}] what each call saw");
        assert_left(&st, &t, &case, &n);
    }
}

/// The same, fired by a write at the call, which only a component reaches here.
async fn h5e_an_updates_hook_counts_the_pending_creations() {
    let Some(runner) = have_runner() else { return };
    let probe = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/obj-remove-probe/target/wasm32-wasip1/release/obj_remove_probe.wasm");
    let Ok(wasm) = std::fs::read(probe) else {
        crate::tests::require_artifact::missing(
            crate::tests::require_artifact::Artifact::Demo,
            "obj_remove_probe.wasm",
        );
        return;
    };
    for (what, op, left) in [
        ("an update-at hook", "updat $t/h/1 j w", Some("w")),
        ("an update-at-if hook", "updatif $t/h/1 j w v", Some("w")),
        ("a remove-at-if hook", "rmatif $t/h/1 j v", None),
    ] {
        let case = HookCase {
            stored: &[("a", "alice"), ("h/1", "alice")],
            marks: vec![("mark", serde_json::json!(["quota"]))],
            ..HookCase::new(what, 2, Value::Null, Value::Null)
        };
        for b in backends(Some(case.cap)) {
            let n = format!("{}: {}", b.name, case.what);
            let st = plain(b.store.clone(), Cfg::PLAIN, Some(&runner));
            let t = tag();
            let alice = who(&t, "alice");
            seed_for_hook(&st, &t, "h/1", "alice");
            seed_mark(&st, &t, "mark");
            let deploy = Request::builder()
                .method("POST")
                .uri(format!("/act/modules?verb={t}/{{id}}:upd&kind=action&exec=public&object=allow&wall_ms=30000"))
                .header(header::AUTHORIZATION, format!("Bearer {}", token(&alice)))
                .header(header::CONTENT_TYPE, "application/wasm")
                .body(Body::from(wasm.clone()))
                .expect("request");
            let r = respond(&st, deploy).await;
            assert_eq!(r.status, StatusCode::CREATED, "[{n}] deploy obj-remove-probe: {}", r.text);
            deploy_hook(&st, &t, &n, &on("onChange", serde_json::json!([["at", "$t/x"]]), "mark")).await;
            let ops = format!("set k v\n{}", op.replace("$t", &t));
            let r = req(&st, "POST", &format!("/act/{t}/a:upd"), Some(&alice), Some("text/plain"), &ops).await;
            assert_eq!(r.status, StatusCode::OK, "[{n}] the invocation is admitted: {}", r.text);
            assert_eq!(r.text, "ok\nok", "[{n}] what each call saw");
            assert_left(&st, &t, &case, &n);
            let attrs = st.store.get_attrs(&format!("{t}/h/1")).expect("get_attrs");
            assert_eq!(attrs.str_of("j"), left, "[{n}] the write is stored");
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Skip {
    HooksOff,
    Paused,
    RegistrantOverQuota,
}

/// A hook that is skipped, for any reason, touches nothing and the call answers as with no hook.
async fn h5e_a_skipped_hook_leaves_the_call_as_it_was() {
    use serde_json::json;
    let Some(runner) = have_runner() else { return };
    for skip in [Skip::HooksOff, Skip::Paused, Skip::RegistrantOverQuota] {
        let what = match skip {
            Skip::HooksOff => "hooks off",
            Skip::Paused => "a paused hook",
            Skip::RegistrantOverQuota => "a registrant over its calls quota",
        };
        // Only a caller who is not the registrant can run while the registrant is over its quota.
        let switched = skip == Skip::RegistrantOverQuota;
        let case = HookCase {
            stored: &[("a", "alice"), ("h/1", "alice")],
            marks: vec![("mark", Value::Null)],
            ..HookCase::new(what, 2, Value::Null, Value::Null)
        };
        for b in backends(Some(case.cap)) {
            let n = format!("{}: {what}", b.name);
            let mut quotas = None;
            let st = state_with(b.store.clone(), Cfg::PLAIN, Some(&runner), Arc::new(Vault::default()), |exec| {
                exec.set_hooks_enabled(skip != Skip::HooksOff);
                if skip == Skip::RegistrantOverQuota {
                    exec.set_quotas(None, Some(1000));
                }
                quotas = Some(exec.ctx().quotas().clone());
            });
            let t = tag();
            seed_mark(&st, &t, "mark");
            deploy_run_and_own(&st, &t, &n).await;
            deploy_hook(&st, &t, &n, &on("onCreate", json!([["at", "$t/x"]]), "mark")).await;
            if skip == Skip::Paused {
                let route = format!("{t}/h/{{id}}:onCreate");
                let rec = st.store.deployment(&route).expect("read record").expect("deployment record");
                let mut v = serde_json::to_value(&rec).expect("record to json");
                v["paused"] = json!(true);
                let rec: DeploymentRecord = serde_json::from_value(v).expect("record from json");
                st.store.put_deployment(&rec).expect("write paused record");
                st.exec.reload_route(&route);
            }
            if skip == Skip::RegistrantOverQuota {
                let account = crate::http_verb::webhook::account::CostAccount::principal(&who(&t, "alice"));
                quotas.as_ref().expect("set above").seed_account_usage(&account, 0, 1000);
            }
            let (by, root) = if switched { ("bob", "a:own") } else { ("alice", "a:run") };
            let ops = json!([["set"], ["at", format!("{t}/h/1")]]).to_string();
            let r = req(&st, "POST", &format!("/act/{t}/{root}"), Some(&who(&t, by)), Some("text/plain"), &ops).await;
            assert_eq!(r.status, StatusCode::OK, "[{n}] the invocation is admitted: {}", r.text);
            assert_eq!(r.json, json!(["ok", "ok"]), "[{n}] what each call saw: {}", r.text);
            assert_left(&st, &t, &case, &n);
        }
    }
}

/// Hooks that fire each other up to the depth limit: the write at the limit fires nothing, and the
/// caller's creation is still admitted.
async fn h5e_hooks_at_the_depth_limit_leave_the_call_as_it_was() {
    use serde_json::json;
    let Some(runner) = have_runner() else { return };
    let case = HookCase {
        stored: &[("a", "alice"), ("h/1", "alice")],
        ..HookCase::new("the depth limit", 2, json!([["set"], ["at", "$t/h/1"]]), json!(["ok", "ok"]))
    };
    for b in backends(Some(case.cap)) {
        let n = format!("{}: {}", b.name, case.what);
        let st = plain(b.store.clone(), Cfg::PLAIN, Some(&runner));
        let t = tag();
        deploy_run_and_own(&st, &t, &n).await;
        for (event, src) in [
            ("onCreate", r#"function invoke(i){ obj.set("n","1"); return "ok"; }"#),
            ("onChange", r#"function invoke(i){ obj.set("n",String(Number(obj.get("n"))+1)); return "ok"; }"#),
        ] {
            deploy_hook(&st, &t, &n, &Hook { by: "alice", at: "h", event, src: HookSrc::Js(src) }).await;
        }
        let ops = case.ops.to_string().replace("$t", &t);
        let uri = format!("/act/{t}/a:run");
        let r = req(&st, "POST", &uri, Some(&who(&t, "alice")), Some("text/plain"), &ops).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] the invocation is admitted: {}", r.text);
        assert_eq!(r.json, case.saw, "[{n}] what each call saw: {}", r.text);
        let attrs = st.store.get_attrs(&format!("{t}/h/1")).expect("get_attrs");
        assert_eq!(attrs.str_of("n"), Some("4"), "[{n}] four firings ran and the fifth did not");
        assert_left(&st, &t, &case, &n);
    }
}

/// The rows a composed call's writes read, and how often a count is read, with and without a cap: a cap
/// reads counts and no row of its own.
async fn h5e_a_cap_adds_no_row_read_for_a_composed_write() {
    use serde_json::json;
    let Some(runner) = have_runner() else { return };
    for atomic in [false, true] {
        let mut uncapped: BTreeMap<&'static str, Vec<usize>> = BTreeMap::new();
        for cap in [None, Some(100)] {
            for b in backends(cap) {
                let n = format!("{} atomic={atomic} cap={cap:?}", b.name);
                let spy = Spy::new(b.store.clone());
                let st = plain(spy.clone(), Cfg::PLAIN.atomic(atomic), Some(&runner));
                let t = tag();
                let alice = who(&t, "alice");
                deploy_run_and_own(&st, &t, &n).await;
                seed(&st, &format!("{t}/c"), &alice);
                spy.reads.lock().unwrap().clear();
                spy.count_reads.store(0, Ordering::SeqCst);
                let ops = json!([[
                    "call",
                    format!("{t}/b:run"),
                    [["set"], ["at", format!("{t}/x")], ["del", format!("{t}/c")]]
                ]]);
                let uri = format!("/act/{t}/a:run");
                let r = req(&st, "POST", &uri, Some(&alice), Some("text/plain"), &ops.to_string()).await;
                assert_eq!(r.status, StatusCode::OK, "[{n}] {}", r.text);
                assert_eq!(r.json, json!([["ok", "ok", "ok"]]), "[{n}] {}", r.text);
                let reads: Vec<usize> = {
                    let all = spy.reads.lock().unwrap();
                    ["b", "x", "c"].iter().map(|p| all.iter().filter(|q| **q == format!("{t}/{p}")).count()).collect()
                };
                assert!(reads.iter().all(|c| *c > 0), "[{n}] the counter saw no read: {reads:?}");
                let counted = spy.count_reads.load(Ordering::SeqCst);
                match cap {
                    None => {
                        assert_eq!(counted, 0, "[{n}] no cap, no count read");
                        uncapped.insert(b.name, reads);
                    }
                    Some(_) => {
                        assert!(counted > 0, "[{n}] control: the count is read under a cap");
                        assert_eq!(Some(&reads), uncapped.get(b.name), "[{n}] rows read for b, x and c");
                    }
                }
                let stored = [format!("{t}/b"), format!("{t}/x"), format!("{t}/c")];
                assert_exact(&st, &alice, &stored, 2, &n);
            }
        }
    }
}

// ---- H7, H8, H9, H10: who is charged -------------------------------------------------------

async fn h7_under_runs_as_owner_the_object_count_follows_the_owner() {
    let Some(runner) = have_runner() else { return };
    for b in backends(Some(2)) {
        let n = b.name;
        let st = plain(b.store.clone(), Cfg::PLAIN, Some(&runner));
        let t = tag();
        let (alice, bob) = (who(&t, "alice"), who(&t, "bob"));
        let mk = |i: u32| format!("{t}/made{i}");
        for i in 1..=3 {
            let src = set_at_src(&mk(i));
            let r = deploy_js(
                &st,
                &alice,
                &format!("verb={t}/mk{i}:go&kind=action&exec=public&object=allow&runs_as=owner"),
                &src,
            )
            .await;
            assert_eq!(r.status, StatusCode::CREATED, "[{n}] deploy mk{i}: {}", r.text);
        }
        let r = invoke(&st, Some(&bob), &format!("{t}/mk1:go")).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] control: bob invokes alice's owner-run verb: {}", r.text);
        assert_eq!(
            owner_of(&st, &mk(1)).as_deref(),
            Some(alice.as_str()),
            "[{n}] the verb's owner owns what it created"
        );
        assert_eq!(count(&st, &alice), 1, "[{n}] alice is charged");
        assert_eq!(count(&st, &bob), 0, "[{n}] bob is not");
        assert_created(&put_json(&st, &alice, &format!("{t}/own")).await, &format!("[{n}] alice reaches her cap"));
        let r = invoke(&st, Some(&bob), &format!("{t}/mk2:go")).await;
        assert_quota(&r, &format!("[{n}] bob runs the owner's verb at the owner's cap"));
        assert!(!exists(&st, &mk(2)), "[{n}] nothing stored");
        assert_eq!(count(&st, &bob), 0, "[{n}] bob's count did not move");
        assert_eq!(count(&st, &alice), 2, "[{n}] and neither did alice's");
    }
}

/// A lifecycle hook runs as its registrant and creates under the registrant's count. At the cap
/// the hook cannot create, and the write that triggered it still succeeds.
async fn h8_a_hook_creation_is_charged_to_the_registrant_and_never_blocks_the_trigger() {
    let Some(runner) = have_runner() else { return };
    for b in backends(Some(2)) {
        let n = b.name;
        let st = plain(b.store.clone(), Cfg::PLAIN, Some(&runner));
        let t = tag();
        let (carol, bob) = (who(&t, "carol"), who(&t, "bob"));
        let ran = format!("{t}/ran");
        let hook = |mk: &str| {
            format!(
                r#"function invoke(i){{ var r = "ok"; try {{ obj.setAt("{mk}","k","v"); }} catch(e) {{ r = String(e && e.message).indexOf("quota") >= 0 ? "quota" : "other"; }} obj.setAt("{ran}","r",r); return "ok"; }}"#
            )
        };
        // The marker the hook updates is carol's own; updating it never counts.
        seed(&st, &ran, &carol);
        let r = deploy_js(
            &st,
            &carol,
            &format!("verb={t}/in/{{id}}:onCreate&kind=action&object=allow"),
            &hook(&format!("{t}/hooked1")),
        )
        .await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] {}", r.text);

        // Control: carol has room (1 of 2), so the hook's creation lands and is charged to her.
        // carol's hook runs only on an object carol may read.
        let open = r#"{"k":"v","$policy":{"read":["public"]}}"#;
        let put_open = |path: String| {
            let (st, bob) = (st.clone(), bob.clone());
            async move { req(&st, "PUT", &format!("/act/{path}"), Some(&bob), Some("application/json"), open).await }
        };
        assert_created(&put_open(format!("{t}/in/a")).await, &format!("[{n}] bob's triggering write"));
        let h1 = format!("{t}/hooked1");
        assert!(wait_for("the hook's creation", || exists(&st, &h1)).await, "[{n}] control: the hook ran and created");
        assert_eq!(
            owner_of(&st, &h1).as_deref(),
            Some(carol.as_str()),
            "[{n}] the registrant owns what the hook created"
        );
        assert_eq!(count(&st, &carol), 2, "[{n}] carol is charged, bob is not");
        assert_eq!(count(&st, &bob), 1, "[{n}] bob has only his own object");

        // Carol is at the cap: the hook for the next write cannot create, the write succeeds.
        let r = deploy_js(
            &st,
            &carol,
            &format!("verb={t}/in/{{id}}:onCreate&kind=action&object=allow"),
            &hook(&format!("{t}/hooked2")),
        )
        .await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] redeploy: {}", r.text);
        assert_created(
            &put_open(format!("{t}/in/b")).await,
            &format!("[{n}] the triggering write still succeeds at the registrant's cap"),
        );
        assert!(exists(&st, &format!("{t}/in/b")), "[{n}] and is stored");
        // Give the hook time to run. Skipped, it leaves no marker; run, it saw the code quota.
        wait_for("the hook's marker", || {
            st.store.get_attrs(&ran).expect("get_attrs").get("r").is_some_and(|v| v != "ok")
        })
        .await;
        let marker = st.store.get_attrs(&ran).expect("get_attrs").str_of("r").map(String::from);
        assert!(
            marker.as_deref() == Some("quota"),
            "[{n}] a hook refused by the cap sees the code quota, never another outcome: {marker:?}"
        );
        assert_ne!(marker.as_deref(), Some("other"), "[{n}]");
        assert!(!exists(&st, &format!("{t}/hooked2")), "[{n}] the hook created nothing past the registrant's cap");
        assert_eq!(count(&st, &carol), 2, "[{n}] carol's count did not move");
    }
}

/// A delegated token acts as its subject: the subject's count is charged, not the actor's.
async fn h9_a_delegated_write_charges_the_subject_not_the_actor() {
    for b in backends(Some(1)) {
        let n = b.name;
        let st = plain(b.store.clone(), Cfg::PLAIN, None);
        let t = tag();
        let (sub, sub2, actor) = (who(&t, "subj"), who(&t, "subjtwo"), who(&t, "actor"));
        let delegated = |subject: &str| {
            let mut g = crate::tests::grants_tests::rec(subject, &actor);
            g.read_only = false;
            if st.store.put_grant(&g).is_err() {
                return None;
            }
            crate::tests::grants_tests::mark_exchanged(&st.store, &g.id);
            let now = crate::store::now_unix();
            Some(crate::auth::mint_hs256(
                &serde_json::json!({"sub": subject, "aud": "restact-delegated", "act": {"sub": actor}, "grant": g.id, "iat": now, "exp": now + 600}),
                SECRET,
            ))
        };
        let (Some(d1), Some(d2)) = (delegated(&sub), delegated(&sub2)) else {
            eprintln!("  (skip) [{n}] store without grant support");
            continue;
        };
        let put = |tok: String, path: String| {
            let st = st.clone();
            async move {
                call(&st, "PUT", &format!("/act/{path}"), Some(&tok), &[], Some("application/json"), r#"{"k":"v"}"#)
                    .await
            }
        };
        // Control: a delegated write is accepted and owned by the subject.
        let ctl = format!("{t}/ctl");
        let r = put(d2, ctl.clone()).await;
        assert_created(&r, &format!("[{n}] control: a delegated creation below the cap"));
        assert_eq!(owner_of(&st, &ctl).as_deref(), Some(sub2.as_str()), "[{n}] the subject owns it");
        assert_eq!(count(&st, &sub2), 1, "[{n}] the subject is charged");
        assert_eq!(count(&st, &actor), 0, "[{n}] the actor is not");

        // The subject is at its cap; the actor has room. The delegated write is the subject's.
        seed(&st, &format!("{t}/held"), &sub);
        let x = format!("{t}/x");
        let r = put(d1, x.clone()).await;
        assert_quota(&r, &format!("[{n}] a delegated creation at the subject's cap"));
        assert!(!exists(&st, &x), "[{n}] nothing stored");
        assert_eq!(count(&st, &actor), 0, "[{n}] the actor's count never moved");
        assert_created(
            &put_json(&st, &actor, &format!("{t}/own")).await,
            &format!("[{n}] the actor's own bearer still creates"),
        );
    }
}

/// On an open host every caller is the anonymous principal, one shared count.
async fn h10_anonymous_callers_share_one_count_on_an_open_host() {
    for b in local_backends(Some(2)) {
        let n = b.name;
        let st = plain(b.store.clone(), Cfg::OPEN, None);
        let t = tag();
        let put = |p: String, who: &'static str| {
            let st = st.clone();
            async move {
                call(
                    &st,
                    "PUT",
                    &format!("/act/{p}"),
                    None,
                    &[("x-forwarded-for", who)],
                    Some("application/json"),
                    r#"{"k":"v"}"#,
                )
                .await
            }
        };
        assert_created(&put(format!("{t}/a"), "198.51.100.1").await, &format!("[{n}] first"));
        assert_created(&put(format!("{t}/b"), "198.51.100.2").await, &format!("[{n}] second, from another address"));
        assert_eq!(count(&st, "anonymous"), 2, "[{n}] control: both are charged to the anonymous principal");
        let r = put(format!("{t}/c"), "198.51.100.3").await;
        assert_quota(&r, &format!("[{n}] a third anonymous creation"));
        assert!(!exists(&st, &format!("{t}/c")), "[{n}] nothing stored");
    }
}

/// On an authenticated host an anonymous caller of a public action charges `anonymous` for what
/// the verb creates.
async fn h10b_an_anonymous_public_action_charges_the_anonymous_count() {
    let Some(runner) = have_runner() else { return };
    for b in local_backends(Some(1)) {
        let n = b.name;
        let st = plain(b.store.clone(), Cfg::PLAIN, Some(&runner));
        let t = tag();
        let alice = who(&t, "alice");
        let src = format!(
            r#"function invoke(i){{ obj.setAt("{t}/anon/" + String(i).length + Date.now() % 100000 + Math.floor(Math.random()*1e9),"k","v"); return "ok"; }}"#
        );
        let r = deploy_js(&st, &alice, &format!("verb={t}/pub:go&kind=action&exec=public"), &src).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] {}", r.text);
        let before = count(&st, "anonymous");
        let r = invoke(&st, None, &format!("{t}/pub:go")).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] control: an anonymous caller runs the public action: {}", r.text);
        assert_eq!(count(&st, "anonymous"), before + 1, "[{n}] the created object is charged to anonymous");
        assert_eq!(count(&st, &alice), 0, "[{n}] the deployer is not charged");
        let r = invoke(&st, None, &format!("{t}/pub:go")).await;
        assert_quota(&r, &format!("[{n}] the anonymous count is at its cap of one"));
    }
}

// ---- H11, H12, H13: order, the hidden object, the operator ---------------------------------

/// A write to a stored object the caller cannot see answers like a write to an empty path.
async fn h11_a_write_to_a_hidden_object_answers_like_an_empty_path_at_the_cap() {
    for b in backends(Some(2)) {
        let n = b.name;
        let st = plain(b.store.clone(), Cfg::PLAIN, None);
        let t = tag();
        let (alice, bob) = (who(&t, "alice"), who(&t, "bob"));
        let hidden = format!("{t}/hidden");
        let empty = format!("{t}/empty");
        // Owner-only read and write: bob cannot see the object at all.
        let private = BTreeMap::from([
            ("k".to_string(), serde_json::Value::from("v".to_string())),
            ("$owner".to_string(), serde_json::Value::from(alice.clone())),
            (
                "$policy".to_string(),
                serde_json::Value::from(
                    r#"{"read":["owner"],"write":["owner"],"delete":["owner"],"inherit":false}"#.to_string(),
                ),
            ),
        ]);
        st.store.put_attrs(&hidden, &private).expect("seed the hidden object");

        // Below the cap: the hidden object keeps its answer, the empty path is created.
        let r = put_json(&st, &bob, &hidden).await;
        assert_eq!(
            r.status,
            StatusCode::NOT_FOUND,
            "[{n}] control: the hidden object answers 404 below the cap: {}",
            r.text
        );
        assert_created(&put_json(&st, &bob, &empty).await, &format!("[{n}] control: the empty path is created"));
        assert_created(&put_json(&st, &bob, &format!("{t}/second")).await, &format!("[{n}] bob reaches his cap"));

        // At the cap: both answer the same refusal, so the answer does not tell them apart.
        let h = put_json(&st, &bob, &hidden).await;
        let e = put_json(&st, &bob, &format!("{t}/third")).await;
        assert_quota(&e, &format!("[{n}] an empty path at the cap"));
        assert_quota(&h, &format!("[{n}] a hidden object at the cap"));
        assert_eq!(h.json["detail"], e.json["detail"], "[{n}] the same detail");
        assert_eq!(owner_of(&st, &hidden).as_deref(), Some(alice.as_str()), "[{n}] the hidden object is untouched");
    }
}

/// Inside an atomic invocation the staged creations count toward a hidden object's answer too:
/// with one held and a cap of two, after one staged create a hidden object answers `quota` like
/// the empty path beside it.
async fn h11b_a_hidden_object_in_an_atomic_frame_answers_like_an_empty_path() {
    let Some(runner) = have_runner() else { return };
    for b in backends(Some(2)) {
        let n = b.name;
        let st = plain(b.store.clone(), Cfg::PLAIN.atomic(true), Some(&runner));
        let t = tag();
        let (alice, bob) = (who(&t, "alice"), who(&t, "bob"));
        let (held, hidden, new1, new2) =
            (format!("{t}/held"), format!("{t}/hidden"), format!("{t}/new1"), format!("{t}/new2"));
        seed(&st, &held, &alice);
        let private = BTreeMap::from([
            ("k".to_string(), serde_json::Value::from("v".to_string())),
            ("$owner".to_string(), serde_json::Value::from(bob.clone())),
            (
                "$policy".to_string(),
                serde_json::Value::from(
                    r#"{"read":["owner"],"write":["owner"],"delete":["owner"],"inherit":false}"#.to_string(),
                ),
            ),
        ]);
        st.store.put_attrs(&hidden, &private).expect("seed the hidden object");
        let src = format!(
            r#"function invoke(i){{
                function code(p){{ try {{ obj.setAt(p,"k","v"); return "no-error"; }} catch(e){{ var m = String(e && e.message); return m.indexOf("quota") >= 0 ? "quota" : m; }} }}
                obj.setAt("{new1}","k","v");
                return code("{hidden}") + "," + code("{new2}");
            }}"#
        );
        let r = deploy_js(&st, &alice, &format!("verb={t}/probe:go&kind=action&exec=public&object=allow"), &src).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] {}", r.text);
        let r = invoke(&st, Some(&alice), &format!("{t}/probe:go")).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] {}", r.text);
        assert!(r.text.contains("quota,quota"), "[{n}] both answer quota: {}", r.text);
        assert!(exists(&st, &new1), "[{n}] the first create is stored");
        assert!(!exists(&st, &new2), "[{n}] the second is absent");
        assert_eq!(owner_of(&st, &hidden).as_deref(), Some(bob.as_str()), "[{n}] the hidden object is untouched");
    }
}

/// The count is judged before the ancestor-claim probe: at the cap a create that would also be an
/// ancestor claim answers `429` and the probe never runs.
async fn h12_the_count_is_judged_before_the_ancestor_probe() {
    for b in backends(Some(1)) {
        let n = b.name;
        let spy = Spy::new(b.store.clone());
        let st = plain(spy.clone(), Cfg::GUARDED, None);
        let t = tag();
        let (alice, bob, carol, dave) = (who(&t, "alice"), who(&t, "bob"), who(&t, "carol"), who(&t, "dave"));
        // Two foreign owners, each one object, so neither seeding passes the cap of one.
        seed(&st, &format!("{t}/x/child"), &alice);
        seed(&st, &format!("{t}/y/child"), &dave);

        // Control: below the cap the same create is an ancestor claim, and the probe is live.
        let probes0 = spy.probes.load(Ordering::SeqCst);
        let r = put_json(&st, &carol, &format!("{t}/x")).await;
        assert_eq!(
            r.status,
            StatusCode::CONFLICT,
            "[{n}] control: an ancestor claim below the cap: {} {}",
            r.status,
            r.text
        );
        assert_eq!(r.json["restact_code"], "ancestor-claim", "[{n}] {}", r.text);
        assert!(
            spy.probes.load(Ordering::SeqCst) > probes0,
            "[{n}] control: the probe ran (else the counter proves nothing)"
        );

        // At the cap: 429, and no probe.
        assert_created(&put_json(&st, &bob, &format!("{t}/own")).await, &format!("[{n}] bob reaches his cap"));
        let probes1 = spy.probes.load(Ordering::SeqCst);
        let r = put_json(&st, &bob, &format!("{t}/y")).await;
        assert_quota(&r, &format!("[{n}] a create that would also be an ancestor claim"));
        assert_eq!(spy.probes.load(Ordering::SeqCst), probes1, "[{n}] the probe did not run for a count refusal");
        assert!(!exists(&st, &format!("{t}/y")), "[{n}] nothing stored");
    }
}

/// The operator's ancestor-claim signal exempts the claim, not the count.
async fn h13_the_operator_signal_does_not_exempt_the_count() {
    // The operator is the fixed subject `op`, whose count outlives a test on PostgreSQL, so Mem and Fs only.
    for b in local_backends(Some(2)) {
        let n = b.name;
        let st = plain(b.store.clone(), Cfg::GUARDED, None);
        let t = tag();
        let alice = who(&t, "alice");
        let signal = [("X-Restact-Operator-Exempt", "ancestor-claim")];
        let tok = token("op");
        let opput = |p: String| {
            let st = st.clone();
            let tok = tok.clone();
            async move {
                call(&st, "PUT", &format!("/act/{p}"), Some(&tok), &signal, Some("application/json"), r#"{"k":"v"}"#)
                    .await
            }
        };
        for x in ["e1", "e2"] {
            seed(&st, &format!("{t}/{x}/child"), &alice);
        }
        // Control: with room, the signal exempts the ancestor claim.
        assert_created(&opput(format!("{t}/e1")).await, &format!("[{n}] control: the signal exempts the claim"));
        assert_created(&opput(format!("{t}/fill")).await, &format!("[{n}] the operator reaches the cap"));
        assert_eq!(count(&st, "op"), 2, "[{n}] control: at the cap");
        let r = opput(format!("{t}/e2")).await;
        assert_quota(&r, &format!("[{n}] a signalled create at the operator's cap"));
        assert!(!exists(&st, &format!("{t}/e2")), "[{n}] nothing stored");
    }
}

/// A reown moves counts and is never refused, even into an owner past the cap.
async fn h13b_a_reown_over_the_cap_succeeds_and_moves_the_counts() {
    for b in backends(Some(2)) {
        let n = b.name;
        let st = plain(b.store.clone(), Cfg::PLAIN, None);
        let t = tag();
        let (alice, bob) = (who(&t, "alice"), who(&t, "bob"));
        let moved = format!("{t}/mv");
        seed(&st, &moved, &bob);
        seed(&st, &format!("{t}/a1"), &alice);
        seed(&st, &format!("{t}/a2"), &alice);
        assert_eq!((count(&st, &alice), count(&st, &bob)), (2, 1), "[{n}] control: alice is at her cap");
        let body =
            serde_json::json!({"from": bob, "to": alice, "path": moved, "subtree": false, "dryRun": false}).to_string();
        let tok = token("op");
        let r = call(&st, "POST", "/admin/reown", Some(&tok), &[], Some("application/json"), &body).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] the reown is not refused over the cap: {}", r.text);
        assert_eq!(owner_of(&st, &moved).as_deref(), Some(alice.as_str()), "[{n}] the object moved");
        assert_eq!(count(&st, &bob), 0, "[{n}] the old owner is debited");
        assert_eq!(count(&st, &alice), 3, "[{n}] the new owner is credited past its cap");
    }
}

// ---- H14: the configuration ----------------------------------------------------------------

#[test]
fn h14_the_cap_parser_reads_unset_empty_and_off_as_no_cap_and_numbers_as_the_cap() {
    use crate::quota::parse_object_cap as p;
    assert_eq!(p(None), Ok(None), "unset is no cap");
    assert_eq!(p(Some("")), Ok(None), "empty is no cap");
    assert_eq!(p(Some("off")), Ok(None), "off is no cap");
    assert_eq!(p(Some("3")), Ok(Some(3)), "a whole number is the cap");
    assert_eq!(p(Some("0")), Ok(Some(0)), "zero is a cap of zero, not no cap");
    assert_eq!(p(Some("10000")), Ok(Some(10_000)));
    for bad in ["-1", "abc", "10k", "1e4", "3.5", "OFF!", "on"] {
        let e = p(Some(bad)).expect_err(bad);
        assert!(e.contains("RESTACT_QUOTA_OBJECTS"), "the refusal for {bad:?} names the variable: {e}");
    }
}

async fn h14_no_cap_never_refuses_and_still_counts_and_a_cap_of_zero_refuses_every_creation() {
    for b in backends(None) {
        let n = b.name;
        let st = plain(b.store.clone(), Cfg::PLAIN, None);
        let t = tag();
        let alice = who(&t, "alice");
        let paths: Vec<String> = (0..6).map(|i| format!("{t}/n{i}")).collect();
        for p in &paths {
            assert_created(&put_json(&st, &alice, p).await, &format!("[{n}] no cap, {p}"));
        }
        assert_exact(&st, &alice, &paths, 6, &format!("[{n}] the counts are kept without a cap"));
    }
    for b in backends(Some(0)) {
        let n = b.name;
        let st = plain(b.store.clone(), Cfg::PLAIN, None);
        let t = tag();
        let alice = who(&t, "alice");
        let r = put_json(&st, &alice, &format!("{t}/z")).await;
        assert_quota(&r, &format!("[{n}] a cap of zero refuses the first creation"));
        assert!(!exists(&st, &format!("{t}/z")), "[{n}] nothing stored");
    }
}

/// Counts written with no cap in force count against a cap set at the next start.
#[tokio::test(flavor = "multi_thread")]
// The shared read guard is held across the awaits on purpose: it keeps the suites that reset the
// whole PostgreSQL database out while this test uses it (the `Be` guard does the same).
#[cfg_attr(feature = "postgres", allow(clippy::await_holding_lock))]
async fn h14b_counts_kept_without_a_cap_bind_when_a_cap_is_set_later() {
    let t = tag();
    let alice = who(&t, "alice");
    let paths: Vec<String> = (0..3).map(|i| format!("{t}/k{i}")).collect();

    let dir = tempfile::tempdir().expect("tempdir");
    {
        let fs = Arc::new(FsStore::open_with_object_cap(dir.path(), None).expect("open"));
        let st = plain(fs, Cfg::PLAIN, None);
        for p in &paths {
            assert_created(&put_json(&st, &alice, p).await, "[fs] created with no cap in force");
        }
    }
    let fs = Arc::new(FsStore::open_with_object_cap(dir.path(), Some(3)).expect("reopen with the cap"));
    let st = plain(fs, Cfg::PLAIN, None);
    assert_eq!(count(&st, &alice), 3, "[fs] the count survived the restart");
    assert_quota(&put_json(&st, &alice, &format!("{t}/k3")).await, "[fs] the next creation after the cap was set");

    #[cfg(feature = "postgres")]
    if let Some(url) = pg_url() {
        let _g = crate::tests::grants_tests::PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
        let _nodes = crate::pg::test_support::scope_for(2, 0);
        let first = plain(pg_store(&url, None), Cfg::PLAIN, None);
        for p in &paths {
            assert_created(&put_json(&first, &alice, p).await, "[postgres] created with no cap in force");
        }
        let second = plain(pg_store(&url, Some(3)), Cfg::PLAIN, None);
        assert_eq!(count(&second, &alice), 3, "[postgres] the count is shared");
        assert_quota(
            &put_json(&second, &alice, &format!("{t}/k3")).await,
            "[postgres] the next creation after the cap was set",
        );
    }
}

// ---- H17: admin reset ------------------------------------------------------------------------

async fn h17_an_admin_reset_clears_the_counts() {
    for b in local_backends(Some(2)) {
        let n = b.name;
        let st = plain(b.store.clone(), Cfg::PLAIN, None);
        let t = tag();
        let alice = who(&t, "alice");
        assert_created(&put_json(&st, &alice, &format!("{t}/a")).await, &format!("[{n}]"));
        assert_created(&put_json(&st, &alice, &format!("{t}/b")).await, &format!("[{n}]"));
        assert_quota(
            &put_json(&st, &alice, &format!("{t}/c")).await,
            &format!("[{n}] control: at the cap before the reset"),
        );
        let tok = token("op");
        let r = call(&st, "POST", "/admin/reset", Some(&tok), &[], None, "").await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] the reset: {}", r.text);
        assert!(!exists(&st, &format!("{t}/a")), "[{n}] control: the rows are gone");
        assert_eq!(count(&st, &alice), 0, "[{n}] and so are the counts");
        assert_created(&put_json(&st, &alice, &format!("{t}/c")).await, &format!("[{n}] the room is whole again"));
        assert_created(&put_json(&st, &alice, &format!("{t}/d")).await, &format!("[{n}]"));
        drop(b.dir);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn h1_to_h6_object_count_put_verb_and_commit_cases() {
    crate::tests::test_support::run_async_cases!(
        h1_a_json_put_creating_past_the_cap_is_429_and_stores_nothing,
        h2_blob_and_secret_creations_past_the_cap_are_429_and_write_no_secret,
        h4_a_verb_creating_past_the_cap_gets_the_quota_code_at_the_call,
        h5_an_invocation_creating_more_than_the_remaining_budget_is_429,
        h6_a_creation_landing_before_the_commit_is_refused_at_the_commit,
        h6b_a_creation_landing_before_a_native_verbs_commit_is_refused_at_the_commit,
        h5b_a_synchronous_foreign_create_counts_the_staged_bound_create,
        h5c_a_composed_creation_counts_the_pending_creations_of_the_frames_above,
        h5d_a_hidden_object_answers_a_composed_creation_like_an_empty_path,
        h5d_a_readable_objects_refusal_at_commit_is_no_count_refusal,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn h5e_object_count_across_a_lifecycle_hook_cases() {
    crate::tests::test_support::run_async_cases!(
        h5e_a_hooks_creation_counts_the_pending_creations_of_the_invocation_that_fired_it,
        h5e_a_binary_writes_hook_counts_the_pending_creations,
        h5e_an_updates_hook_counts_the_pending_creations,
        h5e_a_skipped_hook_leaves_the_call_as_it_was,
        h5e_hooks_at_the_depth_limit_leave_the_call_as_it_was,
        h5e_a_cap_adds_no_row_read_for_a_composed_write,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn h7_to_h10_object_count_owner_hook_delegated_and_anon_cases() {
    crate::tests::test_support::run_async_cases!(
        h7_under_runs_as_owner_the_object_count_follows_the_owner,
        h8_a_hook_creation_is_charged_to_the_registrant_and_never_blocks_the_trigger,
        h9_a_delegated_write_charges_the_subject_not_the_actor,
        h10_anonymous_callers_share_one_count_on_an_open_host,
        h10b_an_anonymous_public_action_charges_the_anonymous_count,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn h11_to_h13_object_count_hidden_probe_operator_and_reown_cases() {
    crate::tests::test_support::run_async_cases!(
        h11_a_write_to_a_hidden_object_answers_like_an_empty_path_at_the_cap,
        h11b_a_hidden_object_in_an_atomic_frame_answers_like_an_empty_path,
        h12_the_count_is_judged_before_the_ancestor_probe,
        h13_the_operator_signal_does_not_exempt_the_count,
        h13b_a_reown_over_the_cap_succeeds_and_moves_the_counts,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn h14_and_h17_object_count_uncapped_zero_and_reset_cases() {
    crate::tests::test_support::run_async_cases!(
        h14_no_cap_never_refuses_and_still_counts_and_a_cap_of_zero_refuses_every_creation,
        h17_an_admin_reset_clears_the_counts,
    );
}
