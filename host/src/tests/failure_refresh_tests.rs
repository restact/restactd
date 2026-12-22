//! What reading a failure costs the store, and who it stays closed to as the verb changes (ADR-0214).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::coordinator::{Coordinator, InProcessCoordinator};
use crate::policy::{ObjectBinding, Policy};
use crate::shared_state::{OpCreate, OpError};
use crate::store::{MemStore, Store};
use crate::tests::failure_authority_tests::{delegated, replaced, set_policy, sub_token, throwing};
use crate::tests::failure_detail_tests::{deploy_js, isolated_state, js_runner, ns, state, MARK};
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{token, Resp, SECRET};
use crate::tests::http_tests::with_reown_policy;
use crate::tests::multi_node_mem_tests::SpanningCoord;
use crate::tests::sec_principal_tests::stock;
use crate::wasm_exec::{NativeVerbSpec, VerbKind, WasmtimeExecutor};

/// Grant mints are rate-limited per subject across the test process, so this module has its own owner.
const OWNER: &str = "fr-owner";

/// A node whose coordinator spans nodes, so reading a failure re-reads definitions from `store`.
fn node(
    store: Arc<dyn Store>,
    coord: &Arc<dyn Coordinator>,
    js: &str,
    with: impl FnOnce(&WasmtimeExecutor, &mut AppState),
) -> Arc<AppState> {
    let quotas = Arc::new(crate::quota::Quotas::from_env());
    let role = crate::wasm_exec::StoreRole::Server;
    let exec = WasmtimeExecutor::with_backends(store.clone(), coord.clone(), quotas, role).expect("executor");
    let exec = Arc::new(exec);
    let st = crate::tests::http_tests::mk_state_bound(
        exec.clone(),
        Some(SECRET.to_vec()),
        Default::default(),
        ObjectBinding::Implicit,
    );
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    st.coordinator = coord.clone();
    with(&exec, &mut st);
    let st = Arc::new(st);
    crate::bootstrap::bootstrap_js_runner(&st, js);
    st
}

fn spanning(base: &Arc<dyn Store>) -> Arc<dyn Coordinator> {
    Arc::new(SpanningCoord(InProcessCoordinator::new(base.clone()).expect("coordinator")))
}

/// One spanning node behind a counting store.
fn counting_node(js: &str) -> (Arc<FaultStore>, Arc<AppState>) {
    let base: Arc<dyn Store> = Arc::new(MemStore::new());
    let count = FaultStore::new(base.clone());
    let st = node(count.clone(), &spanning(&base), js, |_, _| {});
    (count, st)
}

/// Node A, and node B behind a counting store over the same data. B has loaded nothing A deploys.
fn counting_pair(js: &str) -> (Arc<AppState>, Arc<AppState>, Arc<FaultStore>) {
    let base: Arc<dyn Store> = Arc::new(MemStore::new());
    let coord = spanning(&base);
    let count = FaultStore::new(base.clone());
    let a = node(base, &coord, js, |_, _| {});
    let b = node(count.clone(), &coord, js, |_, _| {});
    (a, b, count)
}

/// `(definition scans, record reads, object reads)` so far.
fn reads(s: &FaultStore) -> (usize, usize, usize) {
    (s.route_scans(), s.deployment_reads(), s.get_attrs_log().len())
}

fn since(s: &FaultStore, before: (usize, usize, usize)) -> (usize, usize, usize) {
    let now = reads(s);
    (now.0 - before.0, now.1 - before.1, now.2 - before.2)
}

async fn run_async(st: &Arc<AppState>, who: &str, route: &str) -> String {
    let uri = format!("/act/{route}");
    let r = stock(st, "POST", &uri, Some(who), &[("prefer", "respond-async")], Some(json!({}))).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "respond-async start of {route}: {}", r.text);
    let id = r.json["name"].as_str().and_then(|n| n.strip_prefix("operations/")).expect("operation name").to_string();
    let deadline = Instant::now() + Duration::from_secs(60);
    while poll(st, who, &id).await.json["done"] != true {
        assert!(Instant::now() < deadline, "operation {id} never settled");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    id
}

async fn poll(st: &Arc<AppState>, who: &str, id: &str) -> Resp {
    stock(st, "GET", &format!("/operations/{id}"), Some(who), &[], None).await
}

async fn list(st: &Arc<AppState>, who: &str) -> Resp {
    stock(st, "GET", "/operations", Some(who), &[], None).await
}

#[track_caller]
fn entry(listing: &Resp, id: &str) -> Value {
    assert_eq!(listing.status, StatusCode::OK, "list: {}", listing.text);
    let name = format!("operations/{id}");
    let found = listing.json["operations"].as_array().and_then(|a| a.iter().find(|o| o["name"] == name.as_str()));
    found.cloned().unwrap_or_else(|| panic!("{name} is not listed: {}", listing.text))
}

fn shown(op: &Value) -> bool {
    op["error"]["restact_failure"]["message"].as_str().is_some_and(|m| m.contains(MARK))
}

/// Nothing of the failure text, in an operation that did fail.
#[track_caller]
fn assert_withheld(what: &str, op: &Value) {
    assert_eq!(op["error"]["restact_code"], "script-error", "{what}: {op}");
    assert!(!op.to_string().contains("restact_failure") && !op.to_string().contains(MARK), "{what}: {op}");
}

async fn set_code(st: &Arc<AppState>, who: &str, route: &str, text: &str) {
    let req = Request::builder()
        .method("PUT")
        .uri(format!("/act/{route}/code"))
        .header(header::HOST, "localhost")
        .header(header::AUTHORIZATION, format!("Bearer {who}"))
        .header(header::CONTENT_TYPE, "text/javascript")
        .body(Body::from(throwing(text)))
        .unwrap();
    let resp = crate::grants::test_router(st).oneshot(req).await.expect("response");
    assert!(resp.status().is_success(), "setup: new code for {route}: {}", resp.status());
}

async fn delete_verb(st: &Arc<AppState>, who: &str, route: &str) {
    let r = stock(st, "DELETE", &format!("/act/{route}/code"), Some(who), &[], None).await;
    assert!(r.status.is_success(), "setup: delete {route}: {} {}", r.status, r.text);
}

/// `outer` composes `callee` on its owner's lent authority.
async fn deploy_lending(st: &Arc<AppState>, who: &str, outer: &str, callee: &str) {
    let src = format!("function invoke(i){{ return compose(\"{callee}\"); }}");
    deploy_js(st, who, outer, &format!("&runs_as=owner&calls={callee}"), &src).await;
}

/// The definition scans one refresh of `route` costs.
fn one_refresh(st: &Arc<AppState>, count: &FaultStore, route: &str) -> usize {
    let before = count.route_scans();
    st.exec.refresh_definitions(route).expect("refresh");
    let cost = count.route_scans() - before;
    assert!(cost > 0, "setup: a refresh of {route} scans nothing");
    cost
}

// ---- what a read costs ------------------------------------------------------------------------

#[tokio::test]
async fn a_listing_over_many_replaced_versions_refreshes_the_route_at_most_once() {
    let Some(js) = js_runner() else { return };
    let (count, st) = counting_node(&js);
    let (alice, route) = (token(OWNER), format!("{}:run", ns()));
    deploy_js(&st, &alice, &route, "", &throwing(&format!("{MARK}-0"))).await;
    let mut ids = vec![run_async(&st, &alice, &route).await];
    for v in 1..4 {
        set_code(&st, &alice, &route, &format!("{MARK}-{v}")).await;
        ids.push(run_async(&st, &alice, &route).await);
    }
    let cost = one_refresh(&st, &count, &route);
    let before = reads(&count);
    let all = list(&st, &alice).await;
    let (scans, _, _) = since(&count, before);
    let (current, old) = ids.split_last().expect("four operations");
    assert!(shown(&entry(&all, current)), "the current code's failure is described: {}", all.text);
    for id in old {
        assert!(entry(&all, id)["error"].get("restact_failure").is_none(), "replaced code: {}", all.text);
    }
    assert!(scans <= cost, "one listing scanned {scans} times; one refresh of the route is {cost}");
}

#[tokio::test]
async fn lent_and_direct_failures_of_one_route_share_a_refresh() {
    let Some(js) = js_runner() else { return };
    let (count, st) = counting_node(&js);
    let (alice, n) = (token(OWNER), ns());
    let (callee, outer) = (format!("{n}c:run"), format!("{n}r:run"));
    deploy_js(&st, &alice, &callee, "", &throwing(MARK)).await;
    deploy_lending(&st, &alice, &outer, &callee).await;
    let direct = run_async(&st, &alice, &callee).await;
    let lent = run_async(&st, &alice, &outer).await;
    let cost = one_refresh(&st, &count, &callee);
    let before = reads(&count);
    let all = list(&st, &alice).await;
    let (scans, _, _) = since(&count, before);
    assert!(shown(&entry(&all, &direct)) && shown(&entry(&all, &lent)), "both are described: {}", all.text);
    assert!(scans <= cost, "one listing scanned {scans} times; one refresh of the route is {cost}");
}

/// A deleted or replaced verb costs one keyed read and no refresh.
#[tokio::test]
async fn a_poll_of_a_deleted_or_replaced_verb_runs_no_refresh() {
    let Some(js) = js_runner() else { return };
    let mut wrong = Vec::new();
    for deleted in [true, false] {
        let (count, st) = counting_node(&js);
        let (alice, route) = (token(OWNER), format!("{}:run", ns()));
        deploy_js(&st, &alice, &route, "", &throwing(MARK)).await;
        let id = run_async(&st, &alice, &route).await;
        assert!(shown(&poll(&st, &alice, &id).await.json), "setup: described while the code is held");
        if deleted {
            delete_verb(&st, &alice, &route).await;
        } else {
            let (put, answer) = replaced(&st, Some(&alice), &route, "invoke").await;
            assert!(put, "setup: {answer}");
        }
        let before = reads(&count);
        let r = poll(&st, &alice, &id).await;
        let (scans, records, _) = since(&count, before);
        assert_withheld(if deleted { "deleted" } else { "replaced" }, &r.json);
        if (scans, records) != (0, 1) {
            let what = if deleted { "deleted" } else { "replaced" };
            wrong.push(format!("{what}: {scans} scans and {records} record reads, want 0 and 1"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

async fn authenticated(
    st: &Arc<AppState>,
    bearer: Option<&str>,
) -> (crate::auth::Principal, Option<crate::delegation::Delegation>) {
    let mut h = HeaderMap::new();
    if let Some(t) = bearer {
        h.insert(header::AUTHORIZATION, format!("Bearer {t}").parse().unwrap());
    }
    let auth = crate::edge_auth::authenticate_request_inner(st, &h);
    let (p, _, d) =
        crate::server::middleware::with_delegation_recognised(true, auth).await.expect("a valid credential");
    (p, d)
}

fn code_sha(st: &Arc<AppState>, route: &str) -> String {
    let r = st.store.deployment(route).expect("read").unwrap_or_else(|| panic!("no record for {route}"));
    r.source_sha256.unwrap_or(r.sha256)
}

/// A node that never loaded the verb reads nothing for a caller the credential alone refuses.
#[tokio::test]
async fn a_caller_refused_by_the_credential_alone_costs_no_store_read() {
    let Some(js) = js_runner() else { return };
    let base: Arc<dyn Store> = Arc::new(MemStore::new());
    let coord = spanning(&base);
    let count = FaultStore::new(base.clone());
    let (n, alice) = (ns(), token(OWNER));
    let (route, native) = (format!("{n}/v:run"), format!("{n}n:run"));
    let a = node(base, &coord, &js, |_, _| {});
    let b = node(count.clone(), &coord, &js, |exec, _| {
        let spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for(OWNER));
        exec.register_native_verb(&native, spec, Arc::new(|_| Ok(Vec::new())));
    });
    deploy_js(&a, &alice, &route, "", &throwing(MARK)).await;
    let sha = code_sha(&a, &route);
    let read_only = delegated(&a, OWNER, true).await;
    let write = delegated(&a, OWNER, false).await;
    let sub = sub_token(&a, OWNER, &n).await;
    let cells: [(&str, Option<&str>, &str, bool); 5] = [
        ("anonymous", None, &route, false),
        ("read-only delegate", Some(&read_only), &route, false),
        ("path sub-token", Some(&sub), &route, false),
        ("native verb", Some(&alice), &native, false),
        ("lent authority, a delegate", Some(&write), &route, true),
    ];
    let mut wrong = Vec::new();
    for (what, bearer, at, lent) in cells {
        let (principal, delegation) = authenticated(&b, bearer).await;
        let before = reads(&count);
        assert!(!crate::management::may_replace_code(&b, &principal, &delegation, at, &sha, lent), "{what}");
        let cost = since(&count, before);
        if cost != (0, 0, 0) {
            wrong.push(format!("{what}: (scans, record reads, object reads) = {cost:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The one read of a single node comes after the policy test, so a refused caller costs none and a verb
/// replaced while the policy is read stays withheld.
#[tokio::test]
async fn a_single_node_reads_the_record_only_for_an_admitted_caller() {
    let Some(js) = js_runner() else { return };
    let base: Arc<dyn Store> = Arc::new(MemStore::new());
    let coord: Arc<dyn Coordinator> = Arc::new(InProcessCoordinator::new(base.clone()).expect("coordinator"));
    let count = FaultStore::new(base);
    let st = node(count.clone(), &coord, &js, |_, _| {});
    let (alice, route) = (token(OWNER), format!("{}:run", ns()));
    deploy_js(&st, &alice, &route, "", &throwing(MARK)).await;
    let sha = code_sha(&st, &route);
    for (who, admitted, record_reads) in [("fr-stranger", false, 0), (OWNER, true, 1)] {
        let (principal, delegation) = authenticated(&st, Some(&token(who))).await;
        let before = reads(&count);
        let answer = crate::management::may_replace_code(&st, &principal, &delegation, &route, &sha, false);
        assert_eq!(answer, admitted, "{who}");
        let cost = since(&count, before);
        assert_eq!((cost.0, cost.1), (0, record_reads), "{who}: (scans, record reads)");
    }
}

/// An owner too long for a worker's reply is dropped in-process too.
#[test]
fn an_owner_over_the_cap_is_dropped_when_the_failure_is_placed() {
    for (len, kept) in [(crate::failure::OWNER_MAX_BYTES, true), (crate::failure::OWNER_MAX_BYTES + 1, false)] {
        let mut failure = crate::failure::Failure::trap("boom");
        failure.place("a:run", "sha", &"o".repeat(len), true);
        assert_eq!(!failure.owner().is_empty(), kept, "{len} bytes");
    }
}

// ---- a node that never loaded the verb --------------------------------------------------------

/// Mutants: answer yes for an unloaded route without `admitted()`; read a store fault as a yes.
#[tokio::test]
async fn a_node_that_never_loaded_the_verb_refuses_a_non_writer_and_withholds_on_a_fault() {
    let Some(js) = js_runner() else { return };
    for cell in ["owner", "non-writer", "record read fault", "scan fault"] {
        let (a, b, count) = counting_pair(&js);
        let (alice, route) = (token(OWNER), format!("{}:run", ns()));
        deploy_js(&a, &alice, &route, "", &throwing(MARK)).await;
        let sha = code_sha(&a, &route);
        assert!(b.exec.verb_registration_at(&route).is_none(), "setup: B has not loaded {route}");
        let who = if cell == "non-writer" { token("carol") } else { alice };
        let (principal, delegation) = authenticated(&b, Some(&who)).await;
        match cell {
            "record read fault" => count.fail_deployment_read(&route),
            "scan fault" => count.fail_deployment_routes(),
            _ => {}
        }
        let yes = crate::management::may_replace_code(&b, &principal, &delegation, &route, &sha, false);
        assert_eq!(yes, cell == "owner", "{cell}");
        if cell.ends_with("fault") {
            assert!(count.injected() > 0, "{cell}: the fault never fired");
        }
    }
}

// ---- a stored error no host wrote -------------------------------------------------------------

#[tokio::test]
async fn a_stored_error_that_is_not_an_object_does_not_panic_a_read() {
    if js_runner().is_none() {
        return;
    }
    let st = state(Arc::new(MemStore::new()));
    let (alice, route) = (token(OWNER), format!("{}:run", ns()));
    deploy_js(&st, &alice, &route, "", &throwing(MARK)).await;
    let real = run_async(&st, &alice, &route).await;
    let failure = st.shared.op_get(&real, OWNER).and_then(|v| v.failure).expect("a stored failure");
    let mut wrong = Vec::new();
    for error in [json!("edited by hand"), json!(["edited", "by", "hand"])] {
        let OpCreate::Created(id) = st.shared.op_create(OWNER) else { panic!("setup: no room") };
        st.shared.op_settle(&id, Err(OpError { problem: error.clone(), failure: Some(failure.clone()) }));
        for uri in [format!("/operations/{id}"), "/operations".to_string()] {
            let (st2, alice2, uri2) = (st.clone(), alice.clone(), uri.clone());
            let read = tokio::spawn(async move { stock(&st2, "GET", &uri2, Some(&alice2), &[], None).await }).await;
            match read {
                Ok(r) if r.status == StatusCode::OK => {
                    let op = if uri == "/operations" { entry(&r, &id) } else { r.json };
                    assert_eq!(op["error"], error, "{uri}: the stored error is served as it is");
                }
                Ok(r) => wrong.push(format!("{uri} with {error}: {} {}", r.status, r.text)),
                Err(e) => wrong.push(format!("{uri} with {error}: panicked: {e}")),
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

// ---- a verb re-created or moved ---------------------------------------------------------------

/// The same bytes at the same route under another owner. A lent failure stays closed to both owners.
/// A direct one is read by whoever may replace those bytes now: its text was made on the reader's own
/// authority. Mutant: drop either half of the lent rule.
#[tokio::test]
async fn a_verb_recreated_by_another_owner_opens_no_lent_failure() {
    let Some(js) = js_runner() else { return };
    let (count, st) = counting_node(&js);
    let (alice, carol, n) = (token(OWNER), token("carol"), ns());
    let (callee, outer) = (format!("{n}c:run"), format!("{n}r:run"));
    deploy_js(&st, &alice, &callee, "", &throwing(MARK)).await;
    deploy_lending(&st, &alice, &outer, &callee).await;
    let alice_lent = run_async(&st, &alice, &outer).await;
    let alice_direct = run_async(&st, &alice, &callee).await;
    let carol_lent = run_async(&st, &carol, &outer).await;
    let carol_direct = run_async(&st, &carol, &callee).await;
    assert!(shown(&poll(&st, &alice, &alice_lent).await.json), "setup: the lender reads it");
    assert_withheld("carol before", &poll(&st, &carol, &carol_direct).await.json);

    delete_verb(&st, &alice, &callee).await;
    deploy_js(&st, &carol, &callee, "", &throwing(MARK)).await;

    let before = reads(&count);
    let r = poll(&st, &carol, &carol_lent).await;
    assert_eq!(since(&count, before), (0, 0, 0), "another recorded owner is refused before any read");
    assert_withheld("the new owner, lent", &r.json);
    assert_withheld("the new owner, lent, listed", &entry(&list(&st, &carol).await, &carol_lent));
    assert_withheld("the old owner, lent", &poll(&st, &alice, &alice_lent).await.json);
    assert_withheld("the old owner, direct", &poll(&st, &alice, &alice_direct).await.json);
    let r = poll(&st, &carol, &carol_direct).await;
    assert!(shown(&r.json), "the new owner, direct: {}", r.text);
}

async fn reown(st: &Arc<AppState>, from: &str, to: &str, path: &str) {
    let body = json!({"from": from, "to": to, "path": path, "subtree": false, "dryRun": false});
    let r = stock(st, "POST", "/admin/reown", Some(&token("fr-op")), &[], Some(body)).await;
    assert_eq!(r.status, StatusCode::OK, "setup: reown {path}: {}", r.text);
}

/// Lent text needs the reader to have owned the verb at the failure and to own it now; a `write` grant
/// is not enough. Mutant: drop the current-owner half of the lent rule in `may_replace_code`.
#[tokio::test]
async fn an_old_owner_who_regains_write_does_not_regain_a_lent_failure() {
    if js_runner().is_none() {
        return;
    }
    let mut worlds = vec![("mem", state(Arc::new(MemStore::new())), None)];
    if let Some((st, keep)) = isolated_state() {
        worlds.push(("isolated", st, Some(keep)));
    }
    for (name, st, _keep) in worlds {
        let st = with_reown_policy(st, &["sub:fr-op"]);
        let (alice, carol, n) = (token(OWNER), token("carol"), ns());
        let (callee, outer) = (format!("{n}c:run"), format!("{n}r:run"));
        deploy_js(&st, &alice, &callee, "", &throwing(MARK)).await;
        deploy_lending(&st, &alice, &outer, &callee).await;
        let lent = run_async(&st, &alice, &outer).await;
        let direct = run_async(&st, &alice, &callee).await;

        reown(&st, OWNER, "carol", &format!("{n}c")).await;
        let grant = json!({"write": ["owner", format!("sub:{OWNER}")], "execute": ["public"]});
        set_policy(&st, &carol, &callee, grant).await;
        let r = poll(&st, &alice, &direct).await;
        assert!(shown(&r.json), "{name}: setup: the grant lets her read a direct failure: {}", r.text);
        assert_withheld(&format!("{name} lent, with write"), &poll(&st, &alice, &lent).await.json);
        assert_withheld(&format!("{name} lent, listed"), &entry(&list(&st, &alice).await, &lent));

        reown(&st, "carol", OWNER, &format!("{n}c")).await;
        let r = poll(&st, &alice, &lent).await;
        assert!(shown(&r.json), "{name}: owner again: {}", r.text);
    }
}

// ---- where the test runs ----------------------------------------------------------------------

/// Each synchronous path reads the store for the test only after it has returned the one wasm permit.
/// Mutant, on any path: call `may_replace_code` inside the invocation's blocking task, under that permit.
#[tokio::test(flavor = "multi_thread")]
async fn the_authority_test_runs_after_the_wasm_permit_is_released() {
    let Some(js) = js_runner() else { return };
    let base: Arc<dyn Store> = Arc::new(MemStore::new());
    let count = FaultStore::new(base.clone());
    let st = node(count.clone(), &spanning(&base), &js, |_, st| {
        st.wasm_limiter = Arc::new(tokio::sync::Semaphore::new(1));
        st.http_verbs = Some(crate::http_verb::HttpVerbsConfig::for_test(&[], &[], false));
    });
    crate::discovery::refresh_advertised_features(&st);
    let alice = token(OWNER);
    let http = format!("function handle(i){{ throw new Error({MARK:?}); }}");
    type Headers = &'static [(&'static str, &'static str)];
    let paths: [(&str, &str, String, Headers); 3] = [
        ("unkeyed action", "", throwing(MARK), &[]),
        ("keyed action", "", throwing(MARK), &[("idempotency-key", "fa-permit-action")]),
        ("HTTP verb", "&http=true", http, &[("idempotency-key", "fa-permit-http")]),
    ];
    let mut wrong = Vec::new();
    for (name, extra, src, headers) in paths {
        let route = format!("{}:run", ns());
        deploy_js(&st, &alice, &route, extra, &src).await;
        let park = count.park_next_deployment_routes();
        let call = {
            let (st, alice, uri) = (st.clone(), alice.clone(), format!("/act/{route}"));
            tokio::spawn(async move { stock(&st, "POST", &uri, Some(&alice), headers, Some(json!({}))).await })
        };
        let waiting = park.clone();
        let reached = tokio::task::spawn_blocking(move || waiting.wait_reached(Duration::from_secs(30))).await.unwrap();
        let free = st.wasm_limiter.available_permits();
        park.release();
        let r = call.await.expect("the call");
        assert!(reached, "{name}: the authority test never scanned: {}", r.text);
        assert!(r.json["restact_failure"].is_object(), "{name}: setup: the owner reads the member: {}", r.text);
        if free != 1 {
            wrong.push(name);
        }
    }
    assert!(wrong.is_empty(), "the test held the wasm permit: {wrong:?}");
}

// ---- a task that died -------------------------------------------------------------------------

/// A panic is the host's fault, not the verb's text: nothing is kept for a later read.
#[tokio::test]
async fn a_panicked_asynchronous_task_stores_no_failure() {
    let Some(js) = js_runner() else { return };
    let base: Arc<dyn Store> = Arc::new(MemStore::new());
    let route = format!("{}:run", ns());
    let st = node(base.clone(), &spanning(&base), &js, |exec, _| {
        let spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for(OWNER));
        exec.register_native_verb(&route, spec, Arc::new(|_| panic!("{}", MARK)));
    });
    let alice = token(OWNER);
    let id = run_async(&st, &alice, &route).await;
    let view = st.shared.op_get(&id, OWNER).expect("the operation");
    assert!(view.failure.is_none(), "a failure was stored");
    let r = poll(&st, &alice, &id).await;
    assert_eq!(r.json["error"]["detail"], "the execution task failed", "setup: the task did not die: {}", r.text);
    assert!(!r.text.contains(MARK) && !r.text.contains("restact_failure"), "{}", r.text);
}
