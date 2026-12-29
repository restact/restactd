//! A verb's `object.query` ends at the invocation's wall clock. One host call can spend thousands of
//! store reads, and neither the epoch nor the frame's own wall check can cut a host call, so the
//! loop must look at the clock itself between store batches and before each row's ancestor reads.
//!
//! The unit cells hold one ancestor read on a `FaultStore`, let the deadline pass, and release it;
//! the end-to-end cells use the FIFO rig in `wall_rig`. Run without `RESTACT_DATABASE_URL`: the
//! end-to-end cells' process-isolation worker inherits it.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;

use crate::auth::Principal;
use crate::page_token::{PageTokenError, TokenPlane};
use crate::store::{Attrs, FsStore, MemStore, Store};
use crate::tests::fault_store_tests::{FaultStore, Park};
use crate::tests::grants_tests::{backends, SECRET};
use crate::tests::wall_rig::{self, assert_ends_at_wall, http, run_rig, FifoGuard, Rig};
use crate::tests::wasi_wall_tests::{bounded, setup, MARGIN};
use crate::wasm_exec::WasmtimeExecutor;

const OWNER_ONLY: &str = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;
const PUBLIC_READ: &str = r#"{"read":["public"],"write":["owner"],"delete":["owner"]}"#;
const SCAN_CAP: usize = 10_000;
const ANCESTOR_CAP: usize = 20_000;

static TAG: AtomicU64 = AtomicU64::new(0);

/// Unique per test and backend: the PostgreSQL leg shares one database across tests.
fn tag(prefix: &str) -> String {
    let n = TAG.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    format!("{prefix}{nanos:x}x{n}")
}

fn who(s: &str) -> Principal {
    Principal { subject: Some(s.into()), ..Default::default() }
}

fn exec_inheriting(fault: &Arc<FaultStore>) -> Arc<WasmtimeExecutor> {
    let mut e = WasmtimeExecutor::new(fault.clone()).expect("executor");
    e.set_policy_inheritance(true);
    Arc::new(e)
}

fn put(store: &Arc<dyn Store>, rows: Vec<(String, Attrs)>) {
    for chunk in rows.chunks(2_000) {
        store.put_attrs_batch(chunk).expect("seed");
    }
}

/// `n` rows `q/g000/x ..`, none with a `$policy` of its own and each under its own never-stored
/// `q/gNNN`, so judging one reads that ancestor (a row with its own `$policy` reads none) and then
/// `q`, whose `$policy` decides. `q` is owned by `owner` and carries `q_policy`.
fn seed_groups(store: &Arc<dyn Store>, q: &str, n: usize, owner: &str, q_policy: &str) {
    let mut rows = vec![(q.to_string(), {
        let mut a = Attrs::new();
        a.insert("$owner".into(), json!(owner));
        a.insert("$policy".into(), json!(q_policy));
        a
    })];
    for i in 0..n {
        let mut a = Attrs::new();
        a.insert("$owner".into(), json!(owner));
        a.insert("v".into(), json!("x"));
        rows.push((format!("{q}/g{i:03}/x"), a));
    }
    put(store, rows);
}

fn group_parent(q: &str, i: usize) -> String {
    format!("{q}/g{i:03}")
}

type Page = Result<(Vec<crate::store::QueryObject>, Option<String>), PageTokenError>;

/// Run `query_objects_until` for `who` over `prefix` on a helper thread with a deadline 500 ms out.
/// Once `park` is reached, sleep past the deadline and release it.
#[allow(clippy::too_many_arguments)]
fn run_held(
    name: &str,
    exec: &Arc<WasmtimeExecutor>,
    prefix: &str,
    limit: usize,
    predicate: Option<(&'static str, &'static str)>,
    as_who: &str,
    park: &Arc<Park>,
    what: &str,
) -> Page {
    run_held_caps(name, exec, prefix, limit, predicate, (SCAN_CAP, ANCESTOR_CAP), as_who, park, what)
}

/// As [`run_held`], with the scan cap and the ancestor-read cap named.
#[allow(clippy::too_many_arguments)]
fn run_held_caps(
    name: &str,
    exec: &Arc<WasmtimeExecutor>,
    prefix: &str,
    limit: usize,
    predicate: Option<(&'static str, &'static str)>,
    caps: (usize, usize),
    as_who: &str,
    park: &Arc<Park>,
    what: &str,
) -> Page {
    // Generous against a slow store: the test sleeps past it anyway once the call is held.
    let deadline = Instant::now() + Duration::from_millis(500);
    let (tx, rx) = std::sync::mpsc::channel();
    let (e, pre, w) = (exec.clone(), prefix.to_string(), who(as_who));
    std::thread::spawn(move || {
        let r = e.ctx().query_objects_until(
            TokenPlane::Query,
            &pre,
            None,
            false,
            predicate,
            limit,
            None,
            &w,
            caps.0,
            caps.1,
            Some(deadline),
        );
        let _ = tx.send(r);
    });
    assert!(park.wait_reached(Duration::from_secs(15)), "{name}: {what} was never read, so nothing was held");
    std::thread::sleep(deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(100));
    park.release();
    rx.recv_timeout(Duration::from_secs(20)).unwrap_or_else(|_| panic!("{name}: query did not return"))
}

/// After the held read, only that row's own walk may read: the records above `held`, at most once
/// each. A read of any other path means a later row was judged past the deadline.
fn assert_only_own_walk_after(name: &str, log: &[String], held: &str) {
    let at = log.iter().rposition(|k| k == held).unwrap_or_else(|| panic!("{name}: {held} was never read"));
    let after = &log[at + 1..];
    let ancestors: Vec<&str> = held.match_indices('/').map(|(i, _)| &held[..i]).collect();
    assert!(after.len() <= ancestors.len(), "{name}: more reads after the deadline than one walk makes: {after:?}");
    assert!(
        after.iter().all(|k| ancestors.contains(&k.as_str())),
        "{name}: a later row was judged after the deadline passed in {held}: {after:?}"
    );
}

fn timed_out(r: &Page) -> bool {
    matches!(r, Err(PageTokenError::DeadlinePassed))
}

/// Per-row check: a call held in one row's ancestor read finishes that row's walk (the accepted
/// margin) and stops at the next row, so none of the rows after it is judged (each would read its
/// own ancestor).
#[test]
fn query_wall_stops_between_rows() {
    for b in backends() {
        let q = tag("qw1");
        let fault = FaultStore::new(b.store.clone());
        let exec = exec_inheriting(&fault);
        seed_groups(&b.store, &q, 20, "alice", PUBLIC_READ);
        let held = group_parent(&q, 3);
        let park = fault.park_next_get_attrs(&held);
        let r = run_held(b.name, &exec, &format!("{q}/"), 100, None, "alice", &park, &held);
        assert!(timed_out(&r), "{}: want Err(DeadlinePassed), got {:?}", b.name, r.as_ref().map(|p| p.0.len()));
        assert_only_own_walk_after(b.name, &fault.get_attrs_log(), &held);
    }
}

/// Batch-top check: the deadline passes while the LAST row of the first batch is held. No row
/// matches the predicate, so the page is far from full and a second batch would be fetched; it must
/// not be. `limit` 1 gives a batch of 64.
#[test]
fn query_wall_stops_before_the_next_batch() {
    for b in backends() {
        let q = tag("qw2");
        let fault = FaultStore::new(b.store.clone());
        let exec = exec_inheriting(&fault);
        seed_groups(&b.store, &q, 200, "alice", PUBLIC_READ);
        let held = group_parent(&q, 63);
        let park = fault.park_next_get_attrs(&held);
        let r = run_held(b.name, &exec, &format!("{q}/"), 1, Some(("v", "no-row-has-this")), "alice", &park, &held);
        assert!(timed_out(&r), "{}: want Err(DeadlinePassed), got {:?}", b.name, r.as_ref().map(|p| p.0.len()));
        assert_eq!(fault.query_calls(), 1, "{}: a second store batch was fetched past the deadline", b.name);
    }
}

/// A deadline already past ends the call before any store read: no batch, no record.
#[test]
fn query_wall_past_its_deadline_reads_nothing() {
    for b in backends() {
        let q = tag("qw3");
        let fault = FaultStore::new(b.store.clone());
        let exec = exec_inheriting(&fault);
        seed_groups(&b.store, &q, 10, "alice", PUBLIC_READ);
        // The fixture answers without a deadline, so the refusal below is the deadline's.
        let ok = exec.ctx().query_objects_until(
            TokenPlane::Query,
            &format!("{q}/"),
            None,
            false,
            None,
            100,
            None,
            &who("alice"),
            SCAN_CAP,
            ANCESTOR_CAP,
            None,
        );
        assert_eq!(ok.expect("page").0.len(), 10, "{}: the control query lost rows", b.name);
        let (gets, queries) = (fault.get_attrs_log().len(), fault.query_calls());
        let r = exec.ctx().query_objects_until(
            TokenPlane::Query,
            &format!("{q}/"),
            None,
            false,
            None,
            100,
            None,
            &who("alice"),
            SCAN_CAP,
            ANCESTOR_CAP,
            Some(Instant::now()),
        );
        assert!(timed_out(&r), "{}: want Err(DeadlinePassed), got {:?}", b.name, r.as_ref().map(|p| p.0.len()));
        assert_eq!(fault.get_attrs_log().len(), gets, "{}: a record was read past the deadline", b.name);
        assert_eq!(fault.query_calls(), queries, "{}: a store batch was fetched past the deadline", b.name);
        let via_verb = exec.ctx().verb_query(
            &format!("{q}/"),
            None,
            false,
            None,
            100,
            None,
            &who("alice"),
            Some(Instant::now()),
            64 << 20,
        );
        assert!(timed_out(&via_verb), "{}: verb_query ignored a passed deadline", b.name);
    }
}

/// No deadline, or one far out, changes nothing: a read held for 600 ms still gives the full page.
#[test]
fn query_wall_without_a_deadline_returns_the_full_page() {
    for b in backends() {
        for far in [false, true] {
            let q = tag("qw4");
            let fault = FaultStore::new(b.store.clone());
            let exec = exec_inheriting(&fault);
            seed_groups(&b.store, &q, 20, "alice", PUBLIC_READ);
            let held = group_parent(&q, 3);
            let park = fault.park_next_get_attrs(&held);
            let deadline = far.then(|| Instant::now() + Duration::from_secs(60));
            let (tx, rx) = std::sync::mpsc::channel();
            let (e, pre) = (exec.clone(), format!("{q}/"));
            std::thread::spawn(move || {
                let _ =
                    tx.send(e.ctx().verb_query(&pre, None, false, None, 0, None, &who("alice"), deadline, 64 << 20));
            });
            assert!(
                park.wait_reached(Duration::from_secs(15)),
                "{}: {held} was never read, so nothing was held",
                b.name
            );
            std::thread::sleep(Duration::from_millis(600));
            park.release();
            let r =
                rx.recv_timeout(Duration::from_secs(20)).unwrap_or_else(|_| panic!("{}: query did not return", b.name));
            let (page, next) = r.unwrap_or_else(|e| panic!("{} (far={far}): {e}", b.name));
            assert_eq!(page.len(), 20, "{} (far={far}): the page lost rows", b.name);
            assert!(next.is_none(), "{} (far={far}): a cursor on a complete page", b.name);
        }
    }
}

/// The deadline is checked ahead of the scan cap and the ancestor-read cap: when the row after the
/// held one would trip a cap, the call still ends `DeadlinePassed`, never a short page with a cursor.
/// The held row is the first, so the cap trips at the very next row's check.
#[test]
fn query_wall_deadline_outranks_the_caps() {
    for (what, caps) in [("scan cap", (1, ANCESTOR_CAP)), ("ancestor-read cap", (SCAN_CAP, 1))] {
        for b in backends() {
            let q = tag("qw7");
            let fault = FaultStore::new(b.store.clone());
            let exec = exec_inheriting(&fault);
            seed_groups(&b.store, &q, 20, "alice", PUBLIC_READ);
            let held = group_parent(&q, 0);
            let park = fault.park_next_get_attrs(&held);
            let r = run_held_caps(b.name, &exec, &format!("{q}/"), 100, None, caps, "alice", &park, &held);
            assert!(
                timed_out(&r),
                "{} ({what}): want Err(DeadlinePassed), got {:?}",
                b.name,
                r.as_ref().map(|p| (p.0.len(), p.1.is_some()))
            );
        }
    }
}

/// A property-ordered query passes over the whole prefix inside one store call, so the store itself must stop
/// at the deadline. A descending path page reads no record for its keys, so the check before its first load
/// stops it. The deadline passes inside the key call, before its first read (a hook on the call): no record is
/// read and the call ends `DeadlinePassed`, not `Unavailable`. Mem here; the filesystem store's mid-scan stop is
/// the FIFO cells below.
#[test]
fn query_wall_whole_prefix_scan_stops_at_the_deadline() {
    for (what, order_by, descending) in [("descending", None, true), ("order_by", Some("v"), false)] {
        let mem = Arc::new(MemStore::new());
        let store: Arc<dyn Store> = mem.clone();
        let q = tag("qw6");
        let fault = FaultStore::new(store.clone());
        let exec = exec_inheriting(&fault);
        seed_groups(&store, &q, 20, "alice", PUBLIC_READ);
        let deadline = Instant::now() + Duration::from_millis(500);
        fault.before_query_after(
            0,
            Box::new(move || {
                std::thread::sleep(deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(100))
            }),
        );
        let reads = mem.read_calls();
        let r = exec.ctx().query_objects_until(
            TokenPlane::Query,
            &format!("{q}/"),
            order_by,
            descending,
            None,
            100,
            None,
            &who("alice"),
            SCAN_CAP,
            ANCESTOR_CAP,
            Some(deadline),
        );
        assert_eq!(fault.query_calls(), 1, "{what}: the hook did not run in the first store call, so nothing was held");
        assert!(timed_out(&r), "{what}: want Err(DeadlinePassed), got {:?}", r.as_ref().map(|p| p.0.len()));
        assert_eq!(mem.read_calls(), reads, "{what}: the store read objects after the deadline passed");
        assert!(
            fault.get_attrs_log().is_empty(),
            "{what}: a record was judged after the deadline: {:?}",
            fault.get_attrs_log()
        );
    }
}

// ---- end to end ------------------------------------------------------------------------------

const ROWS: usize = 80;
/// `limit: 1` makes the store batch 64 rows. The rows from here on are only reachable by a second
/// batch, so a query that carries on after the wall blocks on them for good.
const NEVER_WRITTEN_FROM: usize = 70;

fn row(i: usize) -> String {
    format!("p/r{i:02}")
}

fn fifos() -> Vec<String> {
    std::iter::once(0).chain(NEVER_WRITTEN_FROM..ROWS).map(row).collect()
}

/// A descending path-order page loads its rows last first.
fn fifos_descending() -> Vec<String> {
    std::iter::once(ROWS - 1).chain(0..10).map(row).collect()
}

/// Rows owned by bob under their own owner-only `$policy`: alice reads none, so her page never fills
/// and the query keeps fetching batches.
fn seed_rows(_exec: &WasmtimeExecutor, dir: &std::path::Path) {
    seed_dir(dir);
}

fn seed_dir(dir: &std::path::Path) {
    let rows: Vec<(String, Attrs)> = (0..ROWS)
        .map(|i| {
            let mut a = Attrs::new();
            a.insert("$owner".into(), json!("bob"));
            a.insert("$policy".into(), json!(OWNER_ONLY));
            a.insert("v".into(), json!("x"));
            (row(i), a)
        })
        .collect();
    FsStore::open(crate::store::fs_store_root(dir)).unwrap().put_attrs_batch(&rows).expect("seed rows");
}

const JS_PLAIN: &str = r#"function invoke(i){ obj.query({prefix: "p/", limit: 1}); return "returned"; }"#;
const JS_SWALLOW: &str = r#"function invoke(i){ try { obj.query({prefix: "p/", limit: 1}); } catch (e) { return "caught"; } return "returned"; }"#;

const JS_DESCENDING: &str =
    r#"function invoke(i){ obj.query({prefix: "p/", limit: 1, descending: true}); return "returned"; }"#;
const JS_ORDER_BY: &str =
    r#"function invoke(i){ obj.query({prefix: "p/", limit: 1, orderBy: "v"}); return "returned"; }"#;

fn run(what: &'static str, process: bool, src: &'static str) -> Option<wall_rig::Outcome> {
    run_rig(Rig { what, process, js_source: Some(src), input: b"", seed: seed_rows, fifos: fifos() })
}

#[test]
fn query_wall_ends_at_the_wall_in_process() {
    let Some(out) = run("query in-process", false, JS_PLAIN) else { return };
    assert_ends_at_wall("query in-process", out);
}

/// The last row is read first and held past the wall; rows below `p/r10` never come back, so a scan that
/// carries on after the wall hangs.
#[test]
fn query_wall_descending_ends_at_the_wall_in_process() {
    let rig = Rig {
        what: "js descending in-process",
        process: false,
        js_source: Some(JS_DESCENDING),
        input: b"",
        seed: seed_rows,
        fifos: fifos_descending(),
    };
    let Some(out) = run_rig(rig) else { return };
    assert_ends_at_wall("js descending in-process", out);
}

#[test]
fn query_wall_order_by_ends_at_the_wall_in_process() {
    let Some(out) = run("js order_by in-process", false, JS_ORDER_BY) else { return };
    assert_ends_at_wall("js order_by in-process", out);
}

#[test]
fn query_wall_ends_at_the_wall_under_process_isolation() {
    let Some(out) = run("query process-isolation", true, JS_PLAIN) else { return };
    assert_ends_at_wall("query process-isolation", out);
}

/// A script's `try`/`catch` around `obj.query` must not see the timeout: the verb gets
/// `Err(Timeout)`, never the `caught` answer.
#[test]
fn query_wall_js_runner_cannot_swallow_it_in_process() {
    let Some(out) = run("js query in-process", false, JS_SWALLOW) else { return };
    assert_ends_at_wall("js query in-process", out);
}

#[test]
fn query_wall_js_runner_cannot_swallow_it_under_process_isolation() {
    let Some(out) = run("js query process-isolation", true, JS_SWALLOW) else { return };
    assert_ends_at_wall("js query process-isolation", out);
}

/// A query held past the wall answers `504` with the problem code `timeout`.
#[test]
fn query_wall_http_answers_504_timeout() {
    let Some(runner) = wall_rig::js_runner() else { return };
    let dir = tempfile::tempdir().unwrap();
    let _guard = FifoGuard(dir.path().to_path_buf(), fifos());
    let d = dir.path().to_path_buf();
    let (resp, took, wrote) = bounded("query over http", move |rt| {
        let st = setup(|| {
            let store: Arc<dyn Store> = Arc::new(FsStore::open(crate::store::fs_store_root(&d)).unwrap());
            let exec = WasmtimeExecutor::new(store.clone()).unwrap();
            exec.register_script_runtime("text/javascript", &runner).expect("register js runner");
            exec.deploy_source("wl:rig", JS_PLAIN.as_bytes(), wall_rig::opts(true)).expect("deploy js");
            let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
            let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
            st.store = store;
            seed_dir(&d);
            Arc::new(st)
        });
        rt.block_on(async {
            let saved = wall_rig::swap_for_fifos(&d, &fifos());
            let wrote = Arc::new(wall_rig::Written::new());
            wall_rig::write_first_later(&d, &row(0), saved, wrote.clone());
            let t = Instant::now();
            let resp = tokio::time::timeout(MARGIN, http(&st, "POST", "/act/wl:rig", "text/plain", Vec::new()))
                .await
                .unwrap_or_else(|_| panic!("the query call never answered within {MARGIN:?}"));
            (resp, t.elapsed(), wrote.get().is_some())
        })
    });
    assert!(wrote, "the read of the first FIFO was never held, so the rig proved nothing");
    assert!(took >= Duration::from_millis(500), "answered after {took:?}, before the first FIFO was written");
    assert_eq!(resp.0, axum::http::StatusCode::GATEWAY_TIMEOUT, "a query held past the wall: {}", resp.2);
    assert_eq!(resp.1["restact_code"], json!("timeout"), "{}", resp.2);
}
