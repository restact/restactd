//! A frame that traps for any reason but running out of fuel is charged for the CPU it burned (ADR-0022).
//!
//! Cranelift keeps the fuel counter in a register and writes it back to the store only at calls, returns and
//! out-of-gas, so after a trap in a call-free loop the store still reads almost the whole grant. A refund
//! computed from it hands back fuel the verb burned, which evades the per-tenant fuel quota and, under
//! composition, the shared budget.
//!
//! Each cell runs on the in-process executor and under process isolation, where the worker's measure is
//! what the parent debits. The fixtures are call-free loops over locals only, so nothing in the guest flushes
//! the counter before the trap.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::invoke_http_tests::{guest, PLAIN};
use super::webhook_account_tests::{combos, Be, Rig, Stored};
use super::*;
use crate::http_verb::webhook::account::CostAccount;
use crate::http_verb::webhook::account_tests::lookup;
use crate::quota::Quotas;
use crate::tests::link_at_deploy_tests::opts;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

/// Iterations of the burning loop. Each costs at least 3 fuel units (it is six operators) and at most about 10,
/// so the loop burns between 30M and 100M of the default 200M grant: far from empty, never out of fuel.
const LOOP_ITERATIONS: u64 = 10_000_000;
/// The least the loop can have burned, with room under the real figure.
const MIN_BURNED: u64 = 3 * LOOP_ITERATIONS;

/// Counts local 0 (a parameter) down from ten million in a loop with no call, leaving it zero.
const BURN: &str = "(local.set 0 (i32.const 10000000)) (loop $l (local.set 0 (i32.sub (local.get 0) (i32.const 1))) (br_if $l (local.get 0)))";
/// A load past the end of memory, from an address the loop's result decides.
const OUT_OF_BOUNDS: &str = "(drop (i32.load (i32.add (local.get 0) (i32.const -16))))";
/// An integer divide by a zero the loop's result decides.
const DIVIDE_BY_ZERO: &str = "(drop (i32.div_u (i32.const 1) (local.get 0)))";

fn who(s: &str) -> Principal {
    Principal { subject: Some(s.into()), ..Default::default() }
}

/// A fuel cap no cell reaches: it turns the ledger on, so the tally is kept.
fn quotas() -> Quotas {
    Quotas::from_lookup(&lookup(&[("RESTACT_QUOTA_FUEL", "1000000000000000")]))
}

fn route(object: &str) -> String {
    format!("tf{}/{object}:run", NEXT.fetch_add(1, Ordering::SeqCst))
}

/// Deploy `bytes` as the action `route` under `limits`; `compose_to` declares one callee and grants `compose`.
fn deploy(rig: &Rig, route: &str, bytes: &[u8], limits: Limits, compose_to: Option<&str>) {
    let mut o = opts(VerbKind::Action, compose_to.is_some(), false);
    o.limits = limits;
    if let Some(callee) = compose_to {
        o.allowed_calls.insert(callee.to_string());
    }
    rig.exec.deploy(route, bytes, o).expect("deploys");
}

/// One call of `route` as erin, and the fuel her ledger was charged for it. Every cell builds a fresh rig, so
/// the tally holds this call alone.
fn run(rig: &Rig, route: &str) -> (Result<Vec<u8>, InvokeError>, u64) {
    let r = rig.exec.invoke(route, None, &who("erin"), Vec::new());
    (r, rig.quotas.account_usage(&CostAccount::principal("erin")).0)
}

fn rig(be: Be, stored: Stored) -> Rig {
    Rig::new(be, stored, quotas())
}

/// A parent that composes `child` and returns the code of the child's error, or the child's output when it
/// succeeds. Its allocator never reuses memory, so the code survives the message being written after it.
fn composing_guest(child: &str) -> Vec<u8> {
    let len = child.len();
    let src = format!(
        r#"(component
  (import "rest-act:plugin/compose@0.1.0" (instance $c
    (type $e0 (record (field "code" string) (field "message" string)))
    (export "invocation-error" (type $e (eq $e0)))
    (export "invoke" (func (param "verb" string) (param "input" (list u8)) (result (result (list u8) (error $e)))))))
  (core module $mem
    (memory (export "memory") 1)
    (global $bump (mut i32) (i32.const 4096))
    (func (export "realloc") (param i32 i32 i32 i32) (result i32)
      (local $p i32)
      (local.set $p (global.get $bump))
      (global.set $bump (i32.add (global.get $bump) (i32.and (i32.add (local.get 3) (i32.const 7)) (i32.const -8))))
      (local.get $p)))
  (core instance $mi (instantiate $mem))
  (alias export $c "invoke" (func $inv))
  (core func $inv_l (canon lower (func $inv) (memory (core memory $mi "memory")) (realloc (core func $mi "realloc"))))
  (core instance $ci (export "invoke" (func $inv_l)))
  (core module $m
    (import "m" "memory" (memory 1))
    (import "c" "invoke" (func $invoke (param i32 i32 i32 i32 i32)))
    (data (i32.const 128) "{child}")
    (func (export "invoke") (param i32 i32) (result i32)
      (call $invoke (i32.const 128) (i32.const {len}) (i32.const 0) (i32.const 0) (i32.const 96))
      (i32.store (i32.const 0) (i32.const 0))
      (i32.store (i32.const 4) (i32.load (i32.const 100)))
      (i32.store (i32.const 8) (i32.load (i32.const 104)))
      (i32.const 0)))
  (core instance $i (instantiate $m (with "m" (instance $mi)) (with "c" (instance $ci))))
  (type $err0 (record (field "code" string) (field "message" string)))
  (export $err "invocation-error" (type $err0))
  (type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
  (func (export "invoke") (type $f)
    (canon lift (core func $i "invoke") (memory (core memory $mi "memory")) (realloc (core func $mi "realloc")))))"#
    );
    wat::parse_str(&src).expect("fixture is valid WAT")
}

// ---- one frame ------------------------------------------------------------------------------------------

/// A verb that burns a call-free loop and then traps is charged at least what the loop burned, whatever the trap.
#[test]
fn a_trap_after_a_call_free_loop_is_charged_at_least_what_the_loop_burned() {
    for (what, trap) in [("an out-of-bounds load", OUT_OF_BOUNDS), ("a division by zero", DIVIDE_BY_ZERO)] {
        for (be, stored) in combos() {
            let n = format!("[{be:?}/{stored:?}, {what}]");
            let rig = rig(be, stored);
            let r = route("trap");
            deploy(&rig, &r, &guest(false, &format!("{BURN} {trap}")), Limits::default(), None);
            let (result, charged) = run(&rig, &r);
            assert!(result.is_err(), "{n} the verb traps: {result:?}");
            if be == Be::InProc {
                assert!(matches!(result, Err(InvokeError::Trap(_))), "{n} a trap, not a fuel or wall stop: {result:?}");
            }
            assert!(charged >= MIN_BURNED, "{n} the loop burned at least {MIN_BURNED} fuel but the caller was charged {charged}");
        }
    }
}

/// Control: a verb that runs out of fuel is charged its whole grant, exactly.
#[test]
fn a_verb_that_runs_out_of_fuel_is_charged_its_whole_grant() {
    const GRANT: u64 = 5_000_000;
    for (be, stored) in combos() {
        let n = format!("[{be:?}/{stored:?}]");
        let rig = rig(be, stored);
        let r = route("spin");
        deploy(&rig, &r, &guest(false, "(loop $l (br $l))"), Limits { fuel: GRANT, ..Limits::default() }, None);
        let (result, charged) = run(&rig, &r);
        assert!(result.is_err(), "{n} the verb is stopped: {result:?}");
        if be == Be::InProc {
            assert!(matches!(result, Err(InvokeError::OutOfFuel)), "{n} stopped for fuel, not the wall: {result:?}");
        }
        assert_eq!(charged, GRANT, "{n} an out-of-fuel verb is charged its grant");
    }
}

/// Control: a verb that burns the same loop and returns is charged what it burned and gets the rest back, and a
/// verb that does almost nothing is charged almost nothing.
#[test]
fn a_normal_return_is_charged_what_was_burned_and_refunded_the_rest() {
    for (be, stored) in combos() {
        let n = format!("[{be:?}/{stored:?}]");
        let rig = rig(be, stored);
        let r = route("burn");
        deploy(&rig, &r, &guest(false, &format!("{BURN} {PLAIN}")), Limits::default(), None);
        let (result, charged) = run(&rig, &r);
        assert_eq!(result.expect("the verb returns"), b"plain-bytes", "{n}");
        assert!(charged >= MIN_BURNED, "{n} the loop burned at least {MIN_BURNED} fuel but the caller was charged {charged}");
        assert!(charged < 150_000_000, "{n} the unused part of the 200M grant is refunded, not charged: {charged}");

        let rig = self::rig(be, stored);
        let r = route("plain");
        deploy(&rig, &r, &guest(false, PLAIN), Limits::default(), None);
        let (result, charged) = run(&rig, &r);
        result.expect("the verb returns");
        assert!(charged < 100_000, "{n} a verb that does almost nothing is charged almost nothing: {charged}");
    }
}

/// A wall-clock stop in a loop is charged for the CPU it burned in the wall (an epoch interrupt traps mid-loop
/// like any other). The grant is far past what 300 ms can burn, so the fuel limit is not what ends it.
#[test]
fn a_verb_stopped_by_its_wall_is_charged_what_it_burned() {
    for (be, stored) in combos() {
        let n = format!("[{be:?}/{stored:?}]");
        let rig = rig(be, stored);
        let r = route("wall");
        let limits = Limits { fuel: 50_000_000_000, wall_clock_ms: 300, ..Limits::default() };
        deploy(&rig, &r, &guest(false, "(loop $l (br $l))"), limits, None);
        let (result, charged) = run(&rig, &r);
        assert!(result.is_err(), "{n} the verb is stopped: {result:?}");
        if be == Be::InProc {
            assert!(matches!(result, Err(InvokeError::Timeout)), "{n} stopped by the wall, not by fuel: {result:?}");
        }
        assert!(charged >= 5_000_000, "{n} 300 ms of looping burns millions of units, but the caller was charged {charged}");
    }
}

// ---- a composition tree ---------------------------------------------------------------------------------

/// A parent composes a child that burns the loop and traps: the tree's charge is not refunded by the child's
/// stale counter, so the shared budget reflects the burn.
#[test]
fn a_composed_child_that_traps_after_a_loop_is_charged_to_the_tree() {
    for (be, stored) in combos() {
        let n = format!("[{be:?}/{stored:?}]");
        let rig = rig(be, stored);
        let child = route("child");
        let parent = route("parent");
        deploy(&rig, &child, &guest(false, &format!("{BURN} {OUT_OF_BOUNDS}")), Limits::default(), None);
        deploy(&rig, &parent, &composing_guest(&child), Limits::default(), Some(&child));
        let (result, charged) = run(&rig, &parent);
        assert_eq!(result.unwrap_or_else(|e| panic!("{n} the parent returns the child's error code: {e:?}")), b"trap", "{n} the child ran and trapped");
        assert!(charged >= MIN_BURNED, "{n} the child burned at least {MIN_BURNED} fuel but the tree was charged {charged}");
    }
}

/// Control: the same tree with a child that returns is charged what the child burned and refunded the rest.
#[test]
fn a_composed_child_that_returns_after_a_loop_is_charged_what_it_burned() {
    for (be, stored) in combos() {
        let n = format!("[{be:?}/{stored:?}]");
        let rig = rig(be, stored);
        let child = route("child");
        let parent = route("parent");
        deploy(&rig, &child, &guest(false, &format!("{BURN} {PLAIN}")), Limits::default(), None);
        deploy(&rig, &parent, &composing_guest(&child), Limits::default(), Some(&child));
        let (result, charged) = run(&rig, &parent);
        assert_eq!(result.unwrap_or_else(|e| panic!("{n} the parent returns the child's output: {e:?}")), b"plain-bytes", "{n}");
        assert!(charged >= MIN_BURNED, "{n} the child burned at least {MIN_BURNED} fuel but the tree was charged {charged}");
        assert!(charged < 150_000_000, "{n} the unused part of the shared budget is refunded, not charged: {charged}");
    }
}
