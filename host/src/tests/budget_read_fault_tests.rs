//! A store READ fault on the budget plane is `unavailable` (503), never "absent".
//!
//! A store read fault on `state` or a ledger row refuses `unavailable`; only a genuinely absent
//! object reads as absent. Each fault test arms the fault AFTER a healthy control proves the
//! fixture, and asserts `FaultStore::injected()` so a later route or name change breaks it loudly
//! instead of passing vacuously. The absent-row controls pin the tolerated absence.
//!
//! The plane runs only in the server process (a worker's `llm.complete` is refused first), so one
//! executor leg covers it; `FaultStore` wraps any `Store`, so a PostgreSQL leg is the same fixture.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use crate::budget::{
    reconcile, release, reserve, resolve_budget, BudgetRef, ReconcileOutcome, Reservation, ReserveRequest,
    BUDGET_UNCONFIGURED,
};
use crate::store::{MemStore, Store};
use crate::tests::fault_store_tests::FaultStore;
use crate::wasm_exec::{registrant_principal, InvokeError, WasmtimeExecutor};

const WALL: Duration = Duration::from_millis(500);
const FOLD_AFTER: u128 = 60_000;
const STATE: &str = "ws/b/state";
const ROW1: &str = "ws/b/ledger/1";

struct Fixture {
    store: Arc<FaultStore>,
    exec: Arc<WasmtimeExecutor>,
    budget: BudgetRef,
}

/// A governed budget root owned by alice, resolved as the host does.
fn fixture() -> Fixture {
    let store = FaultStore::new(Arc::new(MemStore::new()) as Arc<dyn Store>);
    let exec = Arc::new(WasmtimeExecutor::new(store.clone()).expect("executor"));
    let alice = registrant_principal("alice");
    let policy = json!({"read": ["public"], "write": ["owner"], "delete": ["owner"]});
    let totals = json!({"periodStart": "0", "nextLedgerSeq": "1"});
    let attrs = BTreeMap::from([
        ("$policy".to_string(), serde_json::Value::from(policy.to_string())),
        ("totals".to_string(), serde_json::Value::from(totals.to_string())),
    ]);
    exec.object_put(STATE, &alice, attrs, None).expect("seed state");
    let budget = resolve_budget(exec.ctx(), Some("ws/b"), "alice").expect("resolves");
    Fixture { store, exec, budget }
}

fn req() -> ReserveRequest {
    ReserveRequest {
        principal: "bob".to_string(),
        connector: "connectors/c1".to_string(),
        verb: "ws/1:doThing".to_string(),
        meter_tier: 1,
        estimate_usd_micros: 500,
    }
}

fn reserved(f: &Fixture) -> Reservation {
    reserve(f.exec.ctx(), &f.budget, req(), WALL, 1_000, FOLD_AFTER).expect("healthy reserve")
}

fn code(e: &InvokeError) -> &str {
    match e {
        InvokeError::Refused { code, .. } => code.as_str(),
        other => panic!("expected InvokeError::Refused, got {other:?}"),
    }
}

fn row_has(f: &Fixture, key: &str) -> bool {
    f.exec.object_get(ROW1, &registrant_principal("alice")).expect("row readable").contains_key(key)
}

fn reserved_micros(f: &Fixture) -> String {
    let attrs = f.exec.object_get(STATE, &registrant_principal("alice")).expect("state readable");
    let totals: serde_json::Value =
        serde_json::from_str(attrs.get("totals").and_then(|v| v.as_str()).unwrap()).unwrap();
    totals.get("reservedUsdMicros").and_then(|v| v.as_str()).unwrap_or("0").to_string()
}

// ---- reserve ----

/// A read fault on `state` is `unavailable`, not "the budget disappeared".
#[test]
fn reserve_under_a_state_read_fault_is_unavailable_not_unconfigured() {
    let f = fixture();
    reserved(&f); // control: the fixture reserves
    f.store.fail_get_attrs(STATE);
    let e = reserve(f.exec.ctx(), &f.budget, req(), WALL, 1_000, FOLD_AFTER).expect_err("a fault must refuse");
    assert!(f.store.injected() >= 1, "the fault never fired");
    assert_eq!(code(&e), "unavailable", "got {e:?}");
}

/// Control: `state` genuinely deleted mid-call keeps `budget-unconfigured`.
#[test]
fn reserve_on_a_state_that_is_genuinely_absent_stays_unconfigured() {
    let f = fixture();
    f.exec
        .object_delete(STATE, &registrant_principal("alice"), crate::wasm_exec::CascadeMode::None, None)
        .expect("delete state");
    let e = reserve(f.exec.ctx(), &f.budget, req(), WALL, 1_000, FOLD_AFTER).expect_err("absent state refuses");
    assert_eq!(code(&e), BUDGET_UNCONFIGURED, "got {e:?}");
}

// ---- reconcile / update_row ----

/// A fault reading the row leaves the row without its real cost; that must surface, not read as
/// "no row to update".
#[test]
fn reconcile_under_a_row_read_fault_errors_unavailable_and_does_not_report_success() {
    let f = fixture();
    let r = reserved(&f);
    f.store.fail_get_attrs(ROW1);
    let res = reconcile(f.exec.ctx(), &f.budget, r, ReconcileOutcome::Tier1, WALL, 2_000, FOLD_AFTER);
    assert!(f.store.injected() >= 1, "the fault never fired");
    let e = res.expect_err("a row read fault must not be Ok(())");
    assert_eq!(code(&e), "unavailable", "got {e:?}");
    f.store.heal();
    assert!(!row_has(&f, "reconciledAt"), "the row was never written, so it carries no reconcile stamp");
}

/// A fault reading `state` while reconciling is `unavailable`, not `budget-unconfigured`.
#[test]
fn reconcile_under_a_state_read_fault_is_unavailable_not_unconfigured() {
    let f = fixture();
    let r = reserved(&f);
    f.store.fail_get_attrs(STATE);
    let e = reconcile(f.exec.ctx(), &f.budget, r, ReconcileOutcome::Tier1, WALL, 2_000, FOLD_AFTER)
        .expect_err("a state read fault must refuse");
    assert!(f.store.injected() >= 1, "the fault never fired");
    assert_eq!(code(&e), "unavailable", "got {e:?}");
}

/// Control: a genuinely absent row is tolerated (the reserve's row write never landed).
#[test]
fn reconcile_with_a_genuinely_absent_row_is_ok() {
    let f = fixture();
    let r = reserved(&f);
    f.exec
        .object_delete(ROW1, &registrant_principal("alice"), crate::wasm_exec::CascadeMode::None, None)
        .expect("delete row");
    reconcile(f.exec.ctx(), &f.budget, r, ReconcileOutcome::Tier1, WALL, 2_000, FOLD_AFTER)
        .expect("an absent row is not an error");
}

// ---- release / release_row ----

/// A fault reading the row must not read as "no row": release errors and, being row-first,
/// leaves the reservation held.
#[test]
fn release_under_a_row_read_fault_errors_unavailable_and_does_not_report_success() {
    let f = fixture();
    let r = reserved(&f);
    f.store.fail_get_attrs(ROW1);
    let res = release(f.exec.ctx(), &f.budget, &r, WALL, 2_000, FOLD_AFTER);
    assert!(f.store.injected() >= 1, "the fault never fired");
    let e = res.expect_err("a row read fault must not be Ok(())");
    assert_eq!(code(&e), "unavailable", "got {e:?}");
    f.store.heal();
    assert!(!row_has(&f, "releasedAt"), "the row was never marked released");
    assert_eq!(reserved_micros(&f), "500", "the reservation stays held until a release lands");
}

/// A fault reading `state` while releasing is `unavailable`, not `budget-unconfigured`.
#[test]
fn release_under_a_state_read_fault_is_unavailable_not_unconfigured() {
    let f = fixture();
    let r = reserved(&f);
    f.store.fail_get_attrs(STATE);
    let e = release(f.exec.ctx(), &f.budget, &r, WALL, 2_000, FOLD_AFTER).expect_err("a state read fault must refuse");
    assert!(f.store.injected() >= 1, "the fault never fired");
    assert_eq!(code(&e), "unavailable", "got {e:?}");
}

/// Control: a genuinely absent row releases cleanly and the reservation is returned.
#[test]
fn release_with_a_genuinely_absent_row_is_ok_and_returns_the_reservation() {
    let f = fixture();
    let r = reserved(&f);
    f.exec
        .object_delete(ROW1, &registrant_principal("alice"), crate::wasm_exec::CascadeMode::None, None)
        .expect("delete row");
    release(f.exec.ctx(), &f.budget, &r, WALL, 2_000, FOLD_AFTER).expect("an absent row is not an error");
    assert_eq!(reserved_micros(&f), "0", "the reservation was released");
}

// ---- the other read sites ----

/// `resolve_budget` reads `state` several times (owner, own policy, the config read). Each read's
/// fault is a 503 or, for the policy lookup that has no error channel, a fail-closed
/// `budget-ungoverned`; never `budget-unconfigured`, and at least the owner read and the config
/// read must come back `unavailable`.
#[test]
fn resolve_budget_under_a_one_shot_state_read_fault_is_unavailable_never_unconfigured() {
    let f = fixture();
    let mut unavailable = 0;
    for n in 1..=6 {
        f.store.heal();
        let before = f.store.injected();
        f.store.fail_get_attrs_nth(STATE, n);
        let res = resolve_budget(f.exec.ctx(), Some("ws/b"), "alice");
        if f.store.injected() > before {
            let e = res.expect_err("a fault must refuse");
            match &e {
                InvokeError::Unavailable(_) => unavailable += 1,
                InvokeError::Refused { code, .. } if code == "unavailable" => unavailable += 1,
                InvokeError::Refused { code, .. } if code == "budget-ungoverned" => {}
                other => panic!("read {n}: {other:?}"),
            }
        }
    }
    assert!(unavailable >= 2, "expected the owner read and the config read to answer unavailable, got {unavailable}");
}

/// The fold's row consultation: a fault must refuse the reserve, not bill the estimate over a
/// row that may already be settled.
#[test]
fn reserve_folding_an_expired_entry_under_a_row_read_fault_is_unavailable() {
    let f = fixture();
    reserved(&f);
    f.store.fail_get_attrs(ROW1);
    let later = 1_000 + FOLD_AFTER + 1;
    let e = reserve(f.exec.ctx(), &f.budget, req(), WALL, later, FOLD_AFTER).expect_err("a fault must refuse");
    assert!(f.store.injected() >= 1, "the fault never fired");
    assert_eq!(code(&e), "unavailable", "got {e:?}");
    f.store.heal();
    assert_eq!(reserved_micros(&f), "500", "the entry was not folded");
}

/// `reconcile`'s upfront row check is its own read: faulting only that one refuses before totals
/// are touched.
#[test]
fn reconcile_under_a_one_shot_upfront_row_read_fault_is_unavailable() {
    let f = fixture();
    let r = reserved(&f);
    f.store.fail_get_attrs_nth(ROW1, 1);
    let e = reconcile(f.exec.ctx(), &f.budget, r, ReconcileOutcome::Tier1, WALL, 2_000, FOLD_AFTER)
        .expect_err("the upfront check must refuse");
    assert!(f.store.injected() >= 1, "the fault never fired");
    assert_eq!(code(&e), "unavailable", "got {e:?}");
    assert_eq!(reserved_micros(&f), "500", "totals were not touched");
}

/// Best-effort by design: the stamp pass skips an unreadable row (it stays non-terminal and the
/// later reconcile writes its real figure), so a fault there does not fail the reserve.
#[test]
fn the_folded_row_stamp_is_best_effort_under_a_row_read_fault() {
    let f = fixture();
    reserved(&f);
    // Read 1 is the fold's row consultation; read 2 is the stamp.
    f.store.fail_get_attrs_nth(ROW1, 2);
    let later = 1_000 + FOLD_AFTER + 1;
    reserve(f.exec.ctx(), &f.budget, req(), WALL, later, FOLD_AFTER).expect("a stamp fault does not fail the reserve");
    assert!(f.store.injected() >= 1, "the fault never fired");
    f.store.heal();
    assert!(!row_has(&f, "folded"), "the faulted stamp was skipped");
}

/// `update_row`'s own read: totals have landed when it faults, the error surfaces, and a retry
/// completes the row.
#[test]
fn reconcile_under_a_row_read_fault_after_totals_land_is_unavailable_and_a_retry_completes_the_row() {
    let f = fixture();
    let r = reserved(&f);
    f.store.fail_get_attrs_nth(ROW1, 2);
    let e = reconcile(f.exec.ctx(), &f.budget, r.clone(), ReconcileOutcome::Tier1, WALL, 2_000, FOLD_AFTER)
        .expect_err("update_row's read fault must not be Ok(())");
    assert!(f.store.injected() >= 1, "the fault never fired");
    assert_eq!(code(&e), "unavailable", "got {e:?}");
    assert_eq!(reserved_micros(&f), "0", "totals landed before the row");
    assert!(!row_has(&f, "reconciledAt"));
    reconcile(f.exec.ctx(), &f.budget, r, ReconcileOutcome::Tier1, WALL, 2_000, FOLD_AFTER).expect("retry");
    assert!(row_has(&f, "reconciledAt"));
}
