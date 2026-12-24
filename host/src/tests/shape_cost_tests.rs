//! What one `shape` call costs, on every store: the object's children and nothing else, whatever
//! else the store holds, and a stop at the invocation's wall clock, not at the end of the listing.
//!
//! The store is wrapped in `FaultStore`, which counts every listing and logs every record read.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;

use crate::auth::Principal;
use crate::store::{Attrs, Store};
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::backends;
use crate::wasm_exec::{InvokeError, WasmtimeExecutor};

const OWNER_ONLY: &str = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;
const PUBLIC_READ: &str = r#"{"read":["public"],"write":["owner"],"delete":["owner"]}"#;
/// Reads beyond the child records and `p` itself: an uncached ancestor walk may add a few.
const ANCESTOR_SLACK: usize = 8;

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

fn attrs(owner: &str, policy: &str) -> Attrs {
    let mut a = Attrs::new();
    a.insert("$owner".into(), json!(owner));
    a.insert("$policy".into(), json!(policy));
    a.insert("v".into(), json!("x"));
    a
}

fn seed_all(store: &Arc<dyn Store>, rows: Vec<(String, Attrs)>) {
    for chunk in rows.chunks(5_000) {
        store.put_attrs_batch(chunk).expect("seed");
    }
}

fn exec_over(fault: &Arc<FaultStore>) -> WasmtimeExecutor {
    WasmtimeExecutor::new(fault.clone()).expect("executor")
}

/// With policy inheritance on, a record without a `$policy` is resolved by reading its ancestors.
fn exec_inheriting(fault: &Arc<FaultStore>) -> WasmtimeExecutor {
    let mut e = WasmtimeExecutor::new(fault.clone()).expect("executor");
    e.set_policy_inheritance(true);
    e
}

struct Counts {
    list: usize,
    query: usize,
    children: usize,
    gets: usize,
}

fn counts(f: &FaultStore) -> Counts {
    Counts {
        list: f.list_objects_calls(),
        query: f.query_calls(),
        children: f.object_children_calls(),
        gets: f.get_attrs_log().len(),
    }
}

/// 30 children of `p`, three grandchildren each: the shape of `p` as alice, and what it cost.
fn measure(fault: &Arc<FaultStore>, exec: &WasmtimeExecutor, p: &str) -> (Vec<String>, Counts) {
    let before = counts(fault);
    let shape = exec.ctx().object_shape_checked(p, &who("alice")).expect("shape");
    let after = counts(fault);
    let delta = Counts {
        list: after.list - before.list,
        query: after.query - before.query,
        children: after.children - before.children,
        gets: after.gets - before.gets,
    };
    (shape.children, delta)
}

/// `shape` never lists or queries the whole store, and its cost does not move when the store grows
/// several times over: it asks for the object's children and reads those.
#[test]
fn shape_cost_does_not_list_the_store() {
    for b in backends() {
        let t = tag("shc");
        let _clean = b.scratch(&t);
        let p = format!("{t}/p");
        let fault = FaultStore::new(b.store.clone());
        let exec = exec_over(&fault);
        let mut rows = vec![(p.clone(), attrs("alice", PUBLIC_READ))];
        for i in 0..30 {
            rows.push((format!("{p}/c{i:02}"), attrs("alice", PUBLIC_READ)));
            for g in 0..3 {
                rows.push((format!("{p}/c{i:02}/g{g}"), attrs("alice", PUBLIC_READ)));
            }
        }
        let outside = |lo: usize, hi: usize| -> Vec<(String, Attrs)> {
            (lo..hi).map(|i| (format!("{t}/other/o{i:05}"), attrs("alice", PUBLIC_READ))).collect()
        };
        // The durable stores seed slowly, so their large size is smaller; a whole-store listing still shows.
        let big = if b.name == "mem" { 20_000 } else { 5_000 };
        rows.extend(outside(0, 1_000));
        seed_all(&b.store, rows);
        let want: Vec<String> = (0..30).map(|i| format!("{p}/c{i:02}")).collect();

        let (small_children, small) = measure(&fault, &exec, &p);
        seed_all(&b.store, outside(1_000, big));
        let (big_children, big) = measure(&fault, &exec, &p);

        for (label, children, c) in [("1,000 outside", &small_children, &small), ("large outside", &big_children, &big)]
        {
            assert_eq!(children, &want, "{}: {label}: the thirty children, in path order", b.name);
            assert_eq!(c.list, 0, "{}: {label}: shape must not list the whole store", b.name);
            assert_eq!(c.query, 0, "{}: {label}: shape must not run a store-wide query", b.name);
            assert!(
                c.children >= 1,
                "{}: {label}: the children listing was never used, so the counts prove nothing",
                b.name
            );
            assert!(c.children <= 2, "{}: {label}: {} children pages for thirty children", b.name, c.children);
            assert!(
                c.gets <= 1 + 30 + ANCESTOR_SLACK,
                "{}: {label}: {} record reads for thirty children",
                b.name,
                c.gets
            );
        }
        assert_eq!(
            (small.list, small.query, small.children, small.gets),
            (big.list, big.query, big.children, big.gets),
            "{}: the counts must match at 1,000 and at the large outside size",
            b.name
        );
    }
}

/// The bound counts children the principal cannot read, and grandchildren are never read:
/// 10,001 children, only the last readable to bob, 5,000 grandchildren among the first ones.
#[test]
fn shape_cost_bound_skips_grandchildren_on_every_store() {
    // 10,000 file writes per leg are too slow on the filesystem store; its paging is pinned by the
    // store cells through the shared helper.
    for b in backends().into_iter().filter(|b| b.name != "fs") {
        let t = tag("shb");
        let _clean = b.scratch(&t);
        let p = format!("{t}/p");
        let fault = FaultStore::new(b.store.clone());
        let exec = exec_over(&fault);
        let mut rows = vec![(p.clone(), attrs("alice", PUBLIC_READ))];
        for i in 0..=10_000usize {
            let policy = if i == 10_000 { PUBLIC_READ } else { OWNER_ONLY };
            rows.push((format!("{p}/c{i:06}"), attrs("alice", policy)));
        }
        for i in 0..50usize {
            for g in 0..100 {
                rows.push((format!("{p}/c{i:06}/g{g:03}"), attrs("alice", OWNER_ONLY)));
            }
        }
        seed_all(&b.store, rows);

        let shape = exec.ctx().object_shape_checked(&p, &who("bob")).expect("shape");
        assert!(shape.children.is_empty(), "{}: bob reads none of the first 10,000: {:?}", b.name, shape.children);
        let log = fault.get_attrs_log();
        let read_children: HashSet<&String> = log.iter().filter(|k| k.starts_with(&format!("{p}/c"))).collect();
        assert!(log.iter().all(|k| !k.contains("/g")), "{}: a grandchild was read", b.name);
        assert_eq!(read_children.len(), 10_000, "{}: exactly the first 10,000 children are read", b.name);
        assert!(!read_children.contains(&format!("{p}/c010000")), "{}: the child past the bound is not read", b.name);
    }
}

/// A deadline already past ends the call before any read: no record, no listing.
#[test]
fn shape_cost_past_its_deadline_reads_nothing() {
    for b in backends() {
        let t = tag("shd");
        let _clean = b.scratch(&t);
        let p = format!("{t}/p");
        let fault = FaultStore::new(b.store.clone());
        let exec = exec_over(&fault);
        let mut rows = vec![(p.clone(), attrs("alice", PUBLIC_READ))];
        for i in 0..5 {
            rows.push((format!("{p}/c{i}"), attrs("alice", PUBLIC_READ)));
        }
        seed_all(&b.store, rows);

        // The fixture lists five children without a deadline, so the refusal below is the deadline's.
        let control = exec.ctx().object_shape_checked_until(&p, &who("alice"), None).expect("control");
        assert_eq!(control.children.len(), 5, "{}: control", b.name);

        let before = counts(&fault);
        let r = exec.ctx().object_shape_checked_until(&p, &who("alice"), Some(Instant::now()));
        let after = counts(&fault);
        assert!(
            matches!(r, Err(InvokeError::Timeout)),
            "{}: want Err(Timeout), got {:?}",
            b.name,
            r.map(|s| s.children)
        );
        assert_eq!(after.gets, before.gets, "{}: no record may be read past the deadline", b.name);
        assert_eq!(after.children, before.children, "{}: no children page may be fetched past the deadline", b.name);
        assert_eq!(after.list, before.list, "{}: no store listing past the deadline", b.name);
    }
}

/// Run `shape` of `p` as alice with a deadline 500 ms out; once `park` is reached, sleep past the deadline
/// and release it. Returns the result and every `get_attrs` path in order.
fn run_held(
    name: &str,
    exec: &Arc<WasmtimeExecutor>,
    fault: &Arc<FaultStore>,
    p: &str,
    park: &Arc<crate::tests::fault_store_tests::Park>,
    what: &str,
) -> (Result<usize, InvokeError>, Vec<String>) {
    // Generous against a slow store: the test sleeps past it anyway once the call is held.
    let deadline = Instant::now() + Duration::from_millis(500);
    let (tx, rx) = std::sync::mpsc::channel();
    let (e, pp) = (exec.clone(), p.to_string());
    std::thread::spawn(move || {
        let r = e.ctx().object_shape_checked_until(&pp, &who("alice"), Some(deadline)).map(|s| s.children.len());
        let _ = tx.send(r);
    });
    assert!(park.wait_reached(Duration::from_secs(15)), "{name}: {what} was never reached, so nothing was held");
    std::thread::sleep(deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(100));
    park.release();
    let r = rx.recv_timeout(Duration::from_secs(20)).unwrap_or_else(|_| panic!("{name}: shape did not return"));
    (r, fault.get_attrs_log())
}

fn seed_children(b: &crate::tests::grants_tests::Backend, p: &str, n: usize) {
    let mut rows = vec![(p.to_string(), attrs("alice", PUBLIC_READ))];
    for i in 0..n {
        rows.push((format!("{p}/c{i:05}"), attrs("alice", PUBLIC_READ)));
    }
    seed_all(&b.store, rows);
}

/// As [`seed_children`], with no `$policy` of their own: resolving one walks its ancestors' records (under `exec_inheriting`),
/// so a read after the held one shows the deadline check did not fire.
fn seed_children_without_policy(b: &crate::tests::grants_tests::Backend, p: &str, n: usize) {
    let bare = || {
        let mut a = attrs("alice", PUBLIC_READ);
        a.remove("$policy");
        a
    };
    let mut rows = vec![(p.to_string(), bare())];
    for i in 0..n {
        rows.push((format!("{p}/c{i:05}"), bare()));
    }
    seed_all(&b.store, rows);
}

/// Nothing is read after the last read of `held`.
fn assert_no_read_after(name: &str, log: &[String], held: &str) {
    let at = log.iter().rposition(|k| k == held).unwrap_or_else(|| panic!("{name}: {held} was never read"));
    assert!(log[at + 1..].is_empty(), "{name}: reads after the deadline passed in {held}: {:?}", &log[at + 1..]);
}

/// A call held inside one read stops at the next check once its deadline passes: the children after
/// the held one are never read, and the rest of the listing is never fetched.
#[test]
fn shape_cost_stops_at_the_deadline_between_children() {
    for b in backends() {
        let t = tag("she");
        let _clean = b.scratch(&t);
        let p = format!("{t}/p");
        let fault = FaultStore::new(b.store.clone());
        let exec = Arc::new(exec_over(&fault));
        seed_children(&b, &p, 600);
        // An early child keeps the property free of how long the reads before it take.
        let held = format!("{p}/c00003");
        let park = fault.park_next_get_attrs(&held);
        let (r, log) = run_held(b.name, &exec, &fault, &p, &park, &held);
        assert!(matches!(r, Err(InvokeError::Timeout)), "{}: want Err(Timeout), got {r:?}", b.name);
        let after_held: Vec<&String> = log.iter().filter(|k| k.starts_with(&format!("{p}/c")) && **k > held).collect();
        assert!(after_held.is_empty(), "{}: children read after the deadline: {after_held:?}", b.name);
        assert!(
            fault.object_children_calls() <= 1,
            "{}: {} children pages fetched",
            b.name,
            fault.object_children_calls()
        );
    }
}

/// The check after the object's own record is read: no ancestor read follows the held read of `p`.
#[test]
fn shape_cost_stops_after_the_properties_read() {
    for b in backends() {
        let t = tag("shp");
        let _clean = b.scratch(&t);
        let p = format!("{t}/p");
        let fault = FaultStore::new(b.store.clone());
        let exec = Arc::new(exec_inheriting(&fault));
        seed_children_without_policy(&b, &p, 5);
        let park = fault.park_next_get_attrs(&p);
        let (r, log) = run_held(b.name, &exec, &fault, &p, &park, &p);
        assert!(matches!(r, Err(InvokeError::Timeout)), "{}: want Err(Timeout), got {r:?}", b.name);
        assert_no_read_after(b.name, &log, &p);
        assert_eq!(fault.object_children_calls(), 0, "{}: no children page past the deadline", b.name);
    }
}

/// The check before a child is evaluated: with the last of five children held, no ancestor read of
/// the first child's evaluation follows it.
#[test]
fn shape_cost_stops_before_evaluating_a_child() {
    for b in backends() {
        let t = tag("shv");
        let _clean = b.scratch(&t);
        let p = format!("{t}/p");
        let fault = FaultStore::new(b.store.clone());
        let exec = Arc::new(exec_inheriting(&fault));
        seed_children_without_policy(&b, &p, 5);
        let held = format!("{p}/c00004");
        let park = fault.park_next_get_attrs(&held);
        let (r, log) = run_held(b.name, &exec, &fault, &p, &park, &held);
        assert!(matches!(r, Err(InvokeError::Timeout)), "{}: want Err(Timeout), got {r:?}", b.name);
        assert_no_read_after(b.name, &log, &held);
    }
}

/// The check at the top of the page loop: a parent whose children segments hold only descendants
/// gets empty pages that say to continue, so no child check runs between pages. Held in the first
/// page, the call must not fetch a second one or read the child that sorts after the subtrees.
#[test]
fn shape_cost_stops_between_empty_pages() {
    // The page step budget is a Mem/Fs property; PostgreSQL has no empty continuing page.
    for b in backends().into_iter().filter(|b| b.name != "postgres") {
        let p = format!("{}/p", tag("shg"));
        let fault = FaultStore::new(b.store.clone());
        let exec = Arc::new(exec_over(&fault));
        let mut rows = vec![(p.clone(), attrs("alice", PUBLIC_READ))];
        for i in 0..1_100 {
            rows.push((format!("{p}/d{i:04}/x"), attrs("alice", PUBLIC_READ)));
        }
        rows.push((format!("{p}/zz"), attrs("alice", PUBLIC_READ)));
        seed_all(&b.store, rows);
        // The cell bites only while the step budget ends the first page before any child.
        let (page, next) = b.store.object_children(&p, None, 256).expect("first page");
        assert!(page.is_empty() && next.is_some(), "{}: the first page is not empty and continuing", b.name);
        let park = fault.park_next_object_children();
        let (r, log) = run_held(b.name, &exec, &fault, &p, &park, "the first children page");
        assert!(matches!(r, Err(InvokeError::Timeout)), "{}: want Err(Timeout), got {r:?}", b.name);
        assert_eq!(fault.object_children_calls(), 1, "{}: a second page was fetched past the deadline", b.name);
        assert!(!log.contains(&format!("{p}/zz")), "{}: the child after the subtrees was read", b.name);
    }
}
