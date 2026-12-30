//! Repairing a verb whose stored code is lost, on a store that spans nodes (ADR-0155 D4): only the
//! owner (and, for a root-scope delete, the operator) is let through, judged from the stored row.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::http::{header, StatusCode};
use serde_json::json;

use crate::app_state::AppState;
use crate::compile_cache::sched::Scheduler;
use crate::compile_child::{ChildConfig, CompileMode};
use crate::coordinator::{Coordinator, InProcessCoordinator};
use crate::process_exec::ProcessExecutor;
use crate::store::{sha256_hex, FsStore, MemStore, Store};
use crate::tests::failure_authority_tests::delegated;
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::token;
use crate::tests::multi_node_mem_tests::{
    comp, make_unloadable, node, pair_on, post_module, put_policy_as, row_json, send_bearer, send_full,
    store_root_scope, stored_row, Node, SpanningCoord, PROPS_BODY,
};
use crate::wasm_exec::{StoreRole, WasmtimeExecutor};

#[derive(Clone, Copy, Debug)]
enum Loss {
    Missing,
    Damaged,
}

const LOSSES: [Loss; 2] = [Loss::Missing, Loss::Damaged];

fn lose(fs: &FaultStore, loss: Loss, sha: &str) {
    match loss {
        Loss::Missing => fs.hide_blob(sha),
        Loss::Damaged => fs.corrupt_get_blob(sha),
    }
}

/// Node A on the real store, node B reading it through the fault view.
fn faulty_pair() -> (Arc<FaultStore>, Node, Node) {
    let base: Arc<dyn Store> = Arc::new(MemStore::new());
    let fs = FaultStore::new(base.clone());
    let (a, b) = pair_on(base, fs.clone());
    (fs, a, b)
}

#[derive(Clone, Copy, Debug)]
enum Op {
    Post,
    CreateOnly,
    PutCode,
    Rollback,
    Delete,
    Policy,
    Props,
}

const ALL_OPS: [Op; 7] = [Op::Post, Op::CreateOnly, Op::PutCode, Op::Rollback, Op::Delete, Op::Policy, Op::Props];

struct Answer {
    status: StatusCode,
    retry_after: Option<String>,
    body: String,
}

/// One management request as `who`; `back` is the version a rollback names.
fn run(st: &Arc<AppState>, who: &str, op: Op, route: &str, back: &str) -> Answer {
    run_bearer(st, &token(who), op, route, back, &[])
}

/// As [`run`], with the bearer itself and further request headers.
#[allow(clippy::type_complexity)]
fn run_bearer(st: &Arc<AppState>, bearer: &str, op: Op, route: &str, back: &str, more: &[(&str, &str)]) -> Answer {
    let facet = |f: &str| format!("/act/{route}/{f}");
    let deploy = format!("/act/modules?verb={route}&kind=action");
    let (method, uri, ctype, extra, body): (&str, String, Option<&str>, &[(&str, &str)], Vec<u8>) = match op {
        Op::Post => ("POST", deploy, Some("application/wasm"), &[], comp(3)),
        Op::CreateOnly => ("POST", deploy, Some("application/wasm"), &[("if-none-match", "*")], comp(3)),
        Op::PutCode => ("PUT", facet("code"), Some("application/wasm"), &[], comp(3)),
        Op::Rollback => (
            "POST",
            facet("rollback"),
            Some("application/json"),
            &[],
            json!({ "sha256": back }).to_string().into_bytes(),
        ),
        Op::Delete => ("DELETE", facet("code"), None, &[], Vec::new()),
        Op::Policy => ("PUT", facet("policy"), Some("application/json"), &[], br#"{"execute":"public"}"#.to_vec()),
        Op::Props => ("PUT", facet("props"), Some("application/json"), &[], PROPS_BODY.as_bytes().to_vec()),
    };
    let extra = [extra, more].concat();
    let (status, h, body) = send_bearer(st, bearer, method, &uri, ctype, &extra, body);
    let retry_after = h.get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()).map(str::to_string);
    Answer { status, retry_after, body }
}

/// What `op` by the owner answers on a node that can read the code.
fn healthy_status(op: Op) -> StatusCode {
    match op {
        Op::Post => StatusCode::CREATED,
        Op::CreateOnly => StatusCode::PRECONDITION_FAILED,
        _ => StatusCode::NO_CONTENT,
    }
}

/// What node B's registry holds for `route`.
fn held(n: &Node, route: &str) -> Option<String> {
    let (path, verb) = crate::wasm_exec::split_route(route);
    let found = n.exec.registry().resolve_exact(path, verb)?;
    Some(format!("{} {:?}", found.source_sha256.as_ref().unwrap_or(&found.sha256), found.policy))
}

/// alice deploys `route` on A (carol may write it), B loads that version if `stale`, A deploys a second
/// one and B's view loses it. Returns the first version's sha.
fn lost_verb(fs: &FaultStore, a: &Node, b: &Node, route: &str, loss: Loss, stale: bool) -> String {
    let (s, body) = post_module(a, "alice", route, "kind=action", false, &comp(1));
    assert_eq!(s, StatusCode::CREATED, "setup {route}: {body}");
    let (s, _, body) = put_policy_as(a, "alice", route, json!({"write": ["owner", "sub:carol"]}));
    assert_eq!(s, StatusCode::NO_CONTENT, "setup {route}: {body}");
    if stale {
        b.exec.reload_route(route);
        assert!(held(b, route).is_some(), "setup: B holds the first version of {route}");
    }
    let (s, body) = post_module(a, "alice", route, "kind=action", false, &comp(2));
    assert_eq!(s, StatusCode::CREATED, "setup {route}: {body}");
    lose(fs, loss, &sha256_hex(&comp(2)));
    sha256_hex(&comp(1))
}

/// A refusal of `who` on B, asked twice: same answer, and neither the row nor B's registry moves.
#[allow(clippy::too_many_arguments)]
#[track_caller]
fn assert_refused(
    fs: &FaultStore,
    a: &Node,
    b: &Node,
    who: &str,
    op: Op,
    route: &str,
    back: &str,
    want: (StatusCode, Option<&str>),
    label: &str,
) {
    let (row, entry) = (row_json(a, route), held(b, route));
    for attempt in ["first", "second"] {
        let before = fs.injected();
        let r = run(&b.st, who, op, route, back);
        assert!(fs.injected() > before, "{label} {attempt}: the fault never fired: {} {}", r.status, r.body);
        assert_eq!(r.status, want.0, "{label} {attempt}: {}", r.body);
        assert_eq!(r.retry_after.as_deref(), want.1, "{label} {attempt}: {}", r.body);
        assert_eq!(row_json(a, route), row, "{label} {attempt}: a refused request changed the row");
        assert_eq!(held(b, route), entry, "{label} {attempt}: a refused request changed B's registry");
    }
}

const REFUSED: (StatusCode, Option<&str>) = (StatusCode::SERVICE_UNAVAILABLE, None);

// ---- the owner repairs ---------------------------------------------------------------------------

/// The owner's repair through `st` (node B): the answer, the stored row and, for a deploy, the code B runs.
fn assert_owner_repairs(st: &Arc<AppState>, a: &Node, op: Op, route: &str, back: &str, label: &str) {
    assert_repairs(st, &token("alice"), a, op, route, back, label);
}

/// As [`assert_owner_repairs`], with the credential that repairs.
fn assert_repairs(st: &Arc<AppState>, bearer: &str, a: &Node, op: Op, route: &str, back: &str, label: &str) {
    let want = if matches!(op, Op::Post) { StatusCode::CREATED } else { StatusCode::NO_CONTENT };
    let r = run_bearer(st, bearer, op, route, back, &[]);
    assert_eq!(r.status, want, "{label}: {}", r.body);
    let sha = stored_row(a, route).map(|r| r.sha256);
    match op {
        Op::Delete => assert_eq!(sha, None, "{label}: the row survived"),
        Op::Rollback => assert_eq!(sha.as_deref(), Some(back), "{label}"),
        _ => assert_eq!(sha, Some(sha256_hex(&comp(3))), "{label}"),
    }
}

fn owner_repairs(op: Op) {
    for loss in LOSSES {
        for stale in [false, true] {
            let (fs, a, b) = faulty_pair();
            let route = "rp1:go";
            let back = lost_verb(&fs, &a, &b, route, loss, stale);
            let label = format!("{op:?} {loss:?} stale={stale}");
            let before = fs.injected();
            assert_owner_repairs(&b.st, &a, op, route, &back, &label);
            assert!(fs.injected() > before, "{label}: B never read the lost code");
            if matches!(op, Op::Delete) {
                assert_eq!(held(&b, route), None, "{label}: B kept the deleted verb");
            } else {
                let (s, _, body) = send_full(&b.st, "alice", "POST", &format!("/act/{route}"), None, &[], Vec::new());
                assert_eq!(s, StatusCode::OK, "{label}: the repaired code does not run on B: {body}");
            }
        }
    }
}

fn the_owner_redeploys_lost_code() {
    owner_repairs(Op::Post);
}

fn the_owner_replaces_lost_code_through_the_code_property() {
    owner_repairs(Op::PutCode);
}

fn the_owner_deletes_a_verb_with_lost_code() {
    owner_repairs(Op::Delete);
}

fn the_owner_rolls_back_from_lost_code() {
    owner_repairs(Op::Rollback);
}

#[test]
fn mn_repair_owner_cases() {
    crate::tests::test_support::run_cases!(
        the_owner_redeploys_lost_code,
        the_owner_replaces_lost_code_through_the_code_property,
        the_owner_deletes_a_verb_with_lost_code,
        the_owner_rolls_back_from_lost_code,
    );
}

/// B's held entry names the former owner: the stored row decides, not the entry.
fn the_stored_owner_repairs_and_the_held_entrys_owner_does_not() {
    for loss in LOSSES {
        let (fs, a, b) = faulty_pair();
        let route = "rp2:go";
        assert_eq!(post_module(&a, "alice", route, "kind=action", false, &comp(1)).0, StatusCode::CREATED);
        b.exec.reload_route(route);
        assert!(a.exec.reown(route, "alice", "carol").is_some_and(|r| r.is_ok()), "reown on A");
        let (s, body) = post_module(&a, "carol", route, "kind=action", false, &comp(2));
        assert_eq!(s, StatusCode::CREATED, "carol's deploy on A: {body}");
        lose(&fs, loss, &sha256_hex(&comp(2)));
        let back = sha256_hex(&comp(1));
        assert_refused(&fs, &a, &b, "alice", Op::Post, route, &back, REFUSED, &format!("{loss:?} former owner"));
        let (s, body) = post_module(&b, "carol", route, "kind=action", false, &comp(3));
        assert_eq!(s, StatusCode::CREATED, "{loss:?}: the stored owner's redeploy: {body}");
        assert_eq!(stored_row(&a, route).map(|r| r.owner), Some("carol".to_string()));
    }
}

/// A process-isolation node over `b`'s store view and coordinator. The directory is the workers'.
fn isolated(b: &Node) -> (Arc<AppState>, tempfile::TempDir) {
    let (store, coord) = (b.st.store.clone(), b.st.coordinator.clone());
    let inner = WasmtimeExecutor::with_backends(
        store.clone(),
        coord.clone(),
        Arc::new(crate::quota::Quotas::from_env()),
        StoreRole::Server,
    )
    .expect("executor");
    let dir = tempfile::tempdir().expect("tempdir");
    crate::store::FsStore::open(crate::store::fs_store_root(dir.path()))
        .expect("worker store")
        .page_token_key(&[7u8; 32])
        .expect("page-token key");
    let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).expect("process executor");
    pe.set_confinement(None);
    let st = crate::tests::http_tests::mk_state_bound(
        Arc::new(pe),
        Some(crate::tests::grants_tests::SECRET.to_vec()),
        Default::default(),
        crate::policy::ObjectBinding::Implicit,
    );
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    st.coordinator = coord;
    st.process_isolation = true;
    (Arc::new(st), dir)
}

fn a_process_isolation_node_lets_only_the_owner_redeploy_lost_code() {
    for loss in LOSSES {
        for stale in [false, true] {
            let (fs, a, b) = faulty_pair();
            let (st, _dir) = isolated(&b);
            let route = "rp3:go";
            let back = lost_verb(&fs, &a, &b, route, loss, false);
            if stale {
                // The row's code is lost already, so the first version is planted before the second.
                let row = stored_row(&a, route).expect("stored");
                let mut old = row.clone();
                old.sha256 = back.clone();
                a.st.store.put_deployment(&old).expect("first version");
                st.exec.reload_route(route);
                a.st.store.put_deployment(&row).expect("second version");
                assert!(st.exec.verb_registration_at(route).is_some(), "setup: the node holds the old version");
            }
            let label = format!("isolation {loss:?} stale={stale}");
            let row = row_json(&a, route);
            let r = run(&st, "bob", Op::Post, route, &back);
            assert_eq!((r.status, r.retry_after), (StatusCode::SERVICE_UNAVAILABLE, None), "{label} bob: {}", r.body);
            assert_eq!(row_json(&a, route), row, "{label}: bob changed the row");
            assert_owner_repairs(&st, &a, Op::Post, route, &back, &label);
        }
    }
}

fn an_operator_deletes_another_owners_root_verb_with_lost_code() {
    for loss in LOSSES {
        let (fs, a, b) = faulty_pair();
        let b = with_operator(b);
        store_root_scope(&a, ":go", vec!["owner".into()]);
        lose(&fs, loss, &stored_row(&a, ":go").expect("stored").sha256);
        let before = fs.injected();
        let r = run(&b.st, "ops", Op::Delete, ":go", "");
        assert!(fs.injected() > before, "{loss:?}: B never read the lost code");
        assert_eq!(r.status, StatusCode::NO_CONTENT, "{loss:?}: {}", r.body);
        assert!(stored_row(&a, ":go").is_none(), "{loss:?}: the row survived");
    }
}

/// `n` with `ops` as its root-scope operator.
fn with_operator(n: Node) -> Node {
    let mut st = Arc::try_unwrap(n.st).unwrap_or_else(|_| panic!("state already shared"));
    st.reset_policy = Some(vec![crate::policy::Subject::Sub("ops".to_string())]);
    Node { st: Arc::new(st), exec: n.exec }
}

#[test]
fn mn_repair_stored_record_cases() {
    crate::tests::test_support::run_cases!(
        the_stored_owner_repairs_and_the_held_entrys_owner_does_not,
        a_process_isolation_node_lets_only_the_owner_redeploy_lost_code,
        an_operator_deletes_another_owners_root_verb_with_lost_code,
    );
}

// ---- delegated credentials -----------------------------------------------------------------------

/// A token by which bob acts for `owner`.
fn delegated_for(n: &Node, owner: &str, read_only: bool) -> String {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
    rt.block_on(delegated(&n.st, owner, read_only))
}

const REPAIRS: [Op; 4] = [Op::Post, Op::PutCode, Op::Rollback, Op::Delete];

fn the_owners_write_delegate_repairs_lost_code_like_the_owner() {
    for loss in LOSSES {
        for op in REPAIRS {
            let (fs, a, b) = faulty_pair();
            let route = "rd1:go";
            let back = lost_verb(&fs, &a, &b, route, loss, false);
            let bearer = delegated_for(&a, "alice", false);
            let label = format!("delegate {op:?} {loss:?}");
            let before = fs.injected();
            assert_repairs(&b.st, &bearer, &a, op, route, &back, &label);
            assert!(fs.injected() > before, "{label}: B never read the lost code");
        }
    }
}

fn the_owners_read_only_delegate_is_refused() {
    for loss in LOSSES {
        let (fs, a, b) = faulty_pair();
        let route = "rd2:go";
        let back = lost_verb(&fs, &a, &b, route, loss, false);
        let bearer = delegated_for(&a, "alice", true);
        for op in REPAIRS {
            let (row, entry) = (row_json(&a, route), held(&b, route));
            let r = run_bearer(&b.st, &bearer, op, route, &back, &[]);
            let label = format!("read-only delegate {op:?} {loss:?}");
            assert_eq!(r.status, StatusCode::FORBIDDEN, "{label}: {}", r.body);
            assert!(r.body.contains("delegation-bound"), "{label}: {}", r.body);
            assert_eq!(row_json(&a, route), row, "{label}: the row changed");
            assert_eq!(held(&b, route), entry, "{label}: B's registry changed");
        }
    }
}

fn an_operators_delegate_gets_no_root_delete_of_lost_code() {
    for loss in LOSSES {
        let (fs, a, b) = faulty_pair();
        let b = with_operator(b);
        store_root_scope(&a, ":go", vec!["owner".into()]);
        lose(&fs, loss, &stored_row(&a, ":go").expect("stored").sha256);
        let bearer = delegated_for(&a, "ops", false);
        let (row, before) = (row_json(&a, ":go"), fs.injected());
        let r = run_bearer(&b.st, &bearer, Op::Delete, ":go", "", &[]);
        assert!(fs.injected() > before, "{loss:?}: B never read the lost code: {} {}", r.status, r.body);
        assert_eq!((r.status, r.retry_after), (StatusCode::SERVICE_UNAVAILABLE, None), "{loss:?}: {}", r.body);
        assert_eq!(row_json(&a, ":go"), row, "{loss:?}: the row changed");
        let control = run(&b.st, "ops", Op::Delete, ":go", "");
        assert_eq!(control.status, StatusCode::NO_CONTENT, "{loss:?} operator control: {}", control.body);
    }
}

#[test]
fn mn_repair_delegated_cases() {
    crate::tests::test_support::run_cases!(
        the_owners_write_delegate_repairs_lost_code_like_the_owner,
        the_owners_read_only_delegate_is_refused,
        an_operators_delegate_gets_no_root_delete_of_lost_code,
    );
}

// ---- an owner no caller can be --------------------------------------------------------------------

/// A record owned by `anonymous` belongs to no signed-in caller.
fn an_anonymous_owned_record_keeps_the_503_for_a_signed_in_caller() {
    for loss in LOSSES {
        let (fs, a, b) = faulty_pair();
        let route = "ra1:go";
        let back = lost_verb(&fs, &a, &b, route, loss, false);
        let mut rec = stored_row(&a, route).expect("stored");
        rec.owner = "anonymous".to_string();
        a.st.store.put_deployment(&rec).expect("store write");
        for who in ["bob", "alice"] {
            for op in ALL_OPS {
                assert_refused(&fs, &a, &b, who, op, route, &back, REFUSED, &format!("{who} {op:?} {loss:?}"));
            }
        }
    }
}

#[test]
fn mn_repair_anonymous_owner() {
    an_anonymous_owned_record_keeps_the_503_for_a_signed_in_caller();
}

// ---- a repair a later gate refuses -----------------------------------------------------------------

fn a_repair_refused_by_a_later_gate_changes_no_row_and_the_next_one_succeeds() {
    for loss in LOSSES {
        for op in REPAIRS {
            let (fs, a, b) = faulty_pair();
            let route = "rl1:go";
            let back = lost_verb(&fs, &a, &b, route, loss, false);
            let label = format!("{op:?} {loss:?} stale tag");
            // A deploy takes no If-Match at all; the others compare it with the stored code's tag.
            let want = if matches!(op, Op::Post) { StatusCode::BAD_REQUEST } else { StatusCode::PRECONDITION_FAILED };
            let (row, before) = (row_json(&a, route), fs.injected());
            let r = run_bearer(&b.st, &token("alice"), op, route, &back, &[("if-match", "\"stale\"")]);
            assert!(fs.injected() > before, "{label}: B never read the lost code");
            assert_eq!(r.status, want, "{label}: {}", r.body);
            assert_eq!(row_json(&a, route), row, "{label}: the refused write changed the row");
            assert_owner_repairs(&b.st, &a, op, route, &back, &label);
        }
    }
}

#[test]
fn mn_repair_refused_by_a_later_gate() {
    a_repair_refused_by_a_later_gate_changes_no_row_and_the_next_one_succeeds();
}

// ---- a lost runner --------------------------------------------------------------------------------

/// The record's runner blob is gone and the peer holds another build: the owner's redeploy moves the
/// verb onto it.
fn a_script_verb_with_a_lost_runner_is_redeployed_on_a_peer_with_a_runner() {
    let Some(path) = crate::tests::failure_detail_tests::js_runner() else { return };
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn Store> = Arc::new(FsStore::open(dir.path()).expect("store"));
    let (a, b) = pair_on(store.clone(), store);
    let old = std::fs::read(&path).expect("read the runner");
    // A trailing custom section: a second build of the runner, with its own hash.
    let mut new = old.clone();
    new.extend_from_slice(&[0x00, 0x02, 0x01, b'x']);
    let old_sha = a.exec.register_script_runtime("text/javascript", &old).expect("A's runner");
    let route = "rr1:go";
    let uri = format!("/act/modules?verb={route}&kind=action&wall_ms=30000&lang=text/javascript");
    let source = b"function invoke(i){ return 'ran'; }".to_vec();
    let deploy =
        |n: &Node, who: &str| send_full(&n.st, who, "POST", &uri, Some("text/javascript"), &[], source.clone());
    let (s, _, body) = deploy(&a, "alice");
    assert_eq!(s, StatusCode::CREATED, "setup: {body}");
    std::fs::remove_file(dir.path().join("blobs").join(format!("{old_sha}.wasm"))).expect("lose the runner");
    let new_sha = b.exec.register_script_runtime("text/javascript", &new).expect("B's runner");
    assert_ne!(old_sha, new_sha, "setup: two runners");

    let row = row_json(&a, route);
    let (s, _, body) = deploy(&b, "bob");
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "bob: {body}");
    assert_eq!(row_json(&a, route), row, "bob changed the row");
    let (s, _, body) = deploy(&b, "alice");
    assert_eq!(s, StatusCode::CREATED, "the owner's redeploy: {body}");
    assert_eq!(stored_row(&a, route).map(|r| r.sha256), Some(new_sha));
    let (s, _, body) = send_full(&b.st, "alice", "POST", &format!("/act/{route}"), None, &[], Vec::new());
    assert_eq!(s, StatusCode::OK, "the verb does not run on B: {body}");
}

#[test]
fn mn_repair_lost_runner() {
    a_script_verb_with_a_lost_runner_is_redeployed_on_a_peer_with_a_runner();
}

// ---- a node that already runs on a fence ---------------------------------------------------------

/// B fenced the verb while bob could write it; the owner removes him on A. B must decide on the stored row.
fn a_writer_removed_since_a_node_fenced_the_verb_is_refused_there() {
    for loss in ["read fault", "missing"] {
        for op in [Op::Post, Op::PutCode, Op::Rollback] {
            let (fs, a, b) = faulty_pair();
            let route = "rp4:go";
            let label = format!("{op:?} {loss}");
            for i in [1, 2] {
                let (s, body) = post_module(&a, "alice", route, "kind=action", false, &comp(i));
                assert_eq!(s, StatusCode::CREATED, "setup: {body}");
            }
            let (s, _, body) = put_policy_as(&a, "alice", route, json!({"write": ["owner", "sub:bob"]}));
            assert_eq!(s, StatusCode::NO_CONTENT, "{body}");
            let sha = sha256_hex(&comp(2));
            if loss == "missing" {
                fs.hide_blob(&sha);
            } else {
                fs.fail_get_blob(&sha);
            }
            let before = fs.injected();
            b.exec.reload_all();
            assert!(fs.injected() > before, "{label}: the reconcile never read the code");
            let entry = held(&b, route).expect("setup: B fenced the verb");
            assert!(entry.contains("bob"), "setup: B's fence lets bob write: {entry}");
            let (s, _, body) = put_policy_as(&a, "alice", route, json!({"write": ["owner"]}));
            assert_eq!(s, StatusCode::NO_CONTENT, "remove bob on A: {body}");

            let row = row_json(&a, route);
            let back = sha256_hex(&comp(1));
            for attempt in ["first", "second"] {
                let r = run(&b.st, "bob", op, route, &back);
                assert_eq!(r.status, StatusCode::FORBIDDEN, "{label} {attempt}: {}", r.body);
                assert_eq!(r.retry_after, None, "{label} {attempt}");
                assert_eq!(row_json(&a, route), row, "{label} {attempt}: bob changed the row");
            }
            assert_owner_repairs(&b.st, &a, op, route, &back, &format!("{label} owner control"));
        }
    }
}

#[test]
fn mn_repair_removed_writer_on_a_fenced_node() {
    a_writer_removed_since_a_node_fenced_the_verb_is_refused_there();
}

// ---- the compile child ---------------------------------------------------------------------------

/// A node that compiles deploys in a child, so a code replacement is planned before the lock.
fn compiling_node(store: Arc<dyn Store>, coord: Arc<dyn Coordinator>) -> Node {
    let mut exec = WasmtimeExecutor::with_backends(
        store.clone(),
        coord.clone(),
        Arc::new(crate::quota::Quotas::from_env()),
        StoreRole::Server,
    )
    .expect("executor");
    let exe = crate::tests::delegation_stamp_tests::host_binary().expect("the restactd binary builds");
    exec.set_compile_mode(CompileMode::Child(ChildConfig::new(exe)));
    exec.set_compile_scheduler(Scheduler::new(1, 30));
    let exec = Arc::new(exec);
    let st = crate::tests::http_tests::mk_state_bound(
        exec.clone(),
        Some(crate::tests::grants_tests::SECRET.to_vec()),
        Default::default(),
        crate::policy::ObjectBinding::Implicit,
    );
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    st.coordinator = coord;
    Node { st: Arc::new(st), exec }
}

/// With no entry the replacement was not planned, so the first try is the retryable race answer and the
/// second, deciding on the fence the first left, succeeds.
#[test]
fn mn_repair_through_a_compile_child_succeeds_on_the_retry() {
    let base: Arc<dyn Store> = Arc::new(MemStore::new());
    let fs = FaultStore::new(base.clone());
    let coord: Arc<dyn Coordinator> =
        Arc::new(SpanningCoord(InProcessCoordinator::new(base.clone()).expect("coordinator")));
    let a = node(&base, &coord);
    let b = compiling_node(fs.clone(), coord);
    assert!(b.st.exec.deploy_compiler().is_some(), "setup: B compiles in a child");
    let route = "rp5:go";
    assert_eq!(post_module(&a, "alice", route, "kind=action", false, &comp(1)).0, StatusCode::CREATED);
    fs.hide_blob(&sha256_hex(&comp(1)));

    let r = run(&b.st, "alice", Op::PutCode, route, "");
    assert!(fs.injected() > 0, "B never read the lost code");
    assert_eq!((r.status, r.retry_after.as_deref()), (StatusCode::SERVICE_UNAVAILABLE, Some("1")), "{}", r.body);
    assert!(r.body.contains("the verb changed while this write was being prepared"), "{}", r.body);
    let r = run(&b.st, "alice", Op::PutCode, route, "");
    assert_eq!(r.status, StatusCode::NO_CONTENT, "the retry: {}", r.body);
    assert_eq!(stored_row(&a, route).map(|r| r.sha256), Some(sha256_hex(&comp(3))));
}

// ---- guards --------------------------------------------------------------------------------------

/// Neither a stranger nor a write-list grantee repairs, by any operation; the owner's own policy,
/// property and create-only writes do not either. Each request is well formed: the owner's answer on
/// node A, which reads the code, shows it.
fn lost_code_keeps_the_503_for_everyone_else_and_for_other_writes() {
    for loss in LOSSES {
        for stale in [false, true] {
            let (fs, a, b) = faulty_pair();
            let mut cells: Vec<(&str, Op)> = Vec::new();
            for who in ["bob", "carol"] {
                cells.extend(ALL_OPS.iter().map(|op| (who, *op)));
            }
            cells.extend([("alice", Op::Policy), ("alice", Op::Props), ("alice", Op::CreateOnly)]);
            for (i, (who, op)) in cells.into_iter().enumerate() {
                let route = format!("rg{i}:go");
                let back = lost_verb(&fs, &a, &b, &route, loss, stale);
                let label = format!("{who} {op:?} {loss:?} stale={stale}");
                assert_refused(&fs, &a, &b, who, op, &route, &back, REFUSED, &label);
                let control = run(&a.st, "alice", op, &route, &back);
                assert_eq!(control.status, healthy_status(op), "{label} owner control: {}", control.body);
            }
        }
    }
}

/// The operator's one repair is a root-scope delete.
fn an_operator_repairs_nothing_but_a_root_scope_delete() {
    for loss in LOSSES {
        let (fs, a, b) = faulty_pair();
        let b = with_operator(b);
        let route = "ro1:go";
        let back = lost_verb(&fs, &a, &b, route, loss, false);
        for op in ALL_OPS {
            assert_refused(&fs, &a, &b, "ops", op, route, &back, REFUSED, &format!("ops {op:?} {loss:?}"));
        }
        let control = run(&a.st, "alice", Op::Delete, route, &back);
        assert_eq!(control.status, StatusCode::NO_CONTENT, "owner control: {}", control.body);

        store_root_scope(&a, ":go", vec!["owner".into()]);
        lose(&fs, loss, &stored_row(&a, ":go").expect("stored").sha256);
        assert_refused(&fs, &a, &b, "ops", Op::Post, ":go", "", REFUSED, &format!("ops root POST {loss:?}"));
        assert_refused(&fs, &a, &b, "bob", Op::Delete, ":go", "", (StatusCode::SERVICE_UNAVAILABLE, None), "bob root");
    }
}

/// A retired core-module record is not lost code: nobody repairs it over HTTP.
fn a_retired_record_keeps_the_503_for_the_owner_and_the_operator() {
    for stale in [false, true] {
        let (_fs, a, b) = faulty_pair();
        let b = with_operator(b);
        store_root_scope(&a, ":go", vec!["owner".into()]);
        for route in ["rt1:go", ":go"] {
            if route != ":go" {
                assert_eq!(post_module(&a, "alice", route, "kind=action", false, &comp(1)).0, StatusCode::CREATED);
            }
            if stale {
                b.exec.reload_route(route);
            }
            let back = sha256_hex(&comp(1));
            make_unloadable(&a, route);
            let (row, entry) = (row_json(&a, route), held(&b, route));
            let cells: Vec<(&str, Op)> = if route == ":go" {
                vec![("ops", Op::Delete)]
            } else {
                ALL_OPS.iter().map(|op| ("alice", *op)).collect()
            };
            for (who, op) in cells {
                for attempt in ["first", "second"] {
                    let r = run(&b.st, who, op, route, &back);
                    let label = format!("retired {who} {op:?} {route} stale={stale} {attempt}");
                    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{label}: {}", r.body);
                    assert_eq!(r.retry_after, None, "{label}");
                    assert_eq!(row_json(&a, route), row, "{label}: the row changed");
                    assert_eq!(held(&b, route), entry, "{label}: B's registry changed");
                }
            }
        }
    }
}

/// A read that may work next time answers a retryable 503 and fences nothing.
fn a_transient_read_fault_keeps_the_retryable_503_and_fences_nothing() {
    for fault in ["row", "blob"] {
        for stale in [false, true] {
            for (i, op) in ALL_OPS.into_iter().enumerate() {
                let (fs, a, b) = faulty_pair();
                let route = format!("rf{i}:go");
                assert_eq!(post_module(&a, "alice", &route, "kind=action", false, &comp(1)).0, StatusCode::CREATED);
                if stale {
                    b.exec.reload_route(&route);
                }
                let (s, body) = post_module(&a, "alice", &route, "kind=action", false, &comp(2));
                assert_eq!(s, StatusCode::CREATED, "{body}");
                if fault == "row" {
                    fs.fail_deployment_read(&route);
                } else {
                    fs.fail_get_blob(&sha256_hex(&comp(2)));
                }
                let back = sha256_hex(&comp(1));
                let label = format!("{fault} fault {op:?} stale={stale}");
                let want = (StatusCode::SERVICE_UNAVAILABLE, Some("1"));
                assert_refused(&fs, &a, &b, "alice", op, &route, &back, want, &label);
                let control = run(&a.st, "alice", op, &route, &back);
                assert_eq!(control.status, healthy_status(op), "{label} control: {}", control.body);
            }
        }
    }
}

#[test]
fn mn_repair_guard_cases() {
    crate::tests::test_support::run_cases!(
        lost_code_keeps_the_503_for_everyone_else_and_for_other_writes,
        an_operator_repairs_nothing_but_a_root_scope_delete,
        a_retired_record_keeps_the_503_for_the_owner_and_the_operator,
        a_transient_read_fault_keeps_the_retryable_503_and_fences_nothing,
    );
}
