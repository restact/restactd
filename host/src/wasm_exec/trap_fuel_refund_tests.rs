//! A frame whose guest call ends in a wasm trap is charged its whole grant on the tenant quota (ADR-0022).
//!
//! Cranelift keeps the fuel counter in a register and writes it back to the store only at calls, returns,
//! `unreachable` and out-of-gas (the epoch check does not write it back), so after a trap in a call-free loop
//! the store still reads almost the whole grant. A refund computed from it would hand back fuel the verb burned
//! and evade the per-tenant fuel quota.
//!
//! Each cell runs on three backends: in-process over Mem, in-process over Fs, and process isolation over Fs,
//! where the worker's measure is what the parent debits. The fixtures are call-free loops over locals only, so
//! nothing in the guest flushes the counter before the stop; a fixture that stops with `unreachable` would pass
//! on a broken host and prove nothing.
//!
//! The split: the quota charges a trapped frame its whole grant, while the shared invocation pool still takes the
//! stale refund, so a parent receives a trapping child's error. A stop by a host function, or a verb's own error,
//! comes after a call that saved the counter, so it is charged what it burned.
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

/// Iterations of the burning loop. Each costs exactly 6 fuel units (six operators at one unit each; `loop` and
/// `end` are free), so the loop burns about 60M of the default 200M grant: far from empty, never out of fuel.
const LOOP_ITERATIONS: u64 = 10_000_000;
/// The least the loop can have burned, with room under the real figure.
const MIN_BURNED: u64 = 3 * LOOP_ITERATIONS;
/// A wall far past what the loop needs, so a slow machine never ends a cell by the wall.
const WALL_MS: u64 = 10_000;

/// Counts local 0 (a parameter) down in a loop with no call, leaving it zero.
fn burn() -> String {
    format!("(local.set 0 (i32.const {LOOP_ITERATIONS})) (loop $l (local.set 0 (i32.sub (local.get 0) (i32.const 1))) (br_if $l (local.get 0)))")
}
/// A load past the end of memory, from an address the loop's result decides.
const OUT_OF_BOUNDS: &str = "(drop (i32.load (i32.add (local.get 0) (i32.const -16))))";
/// An integer divide by a zero the loop's result decides.
const DIVIDE_BY_ZERO: &str = "(drop (i32.div_u (i32.const 1) (local.get 0)))";
/// Returns `Err{code: "plain", message: "plain"}` through the return area at 32, clear of the output at 64.
const ERR: &str = "(i32.store8 (i32.const 32) (i32.const 1)) (i32.store (i32.const 36) (i32.const 176)) (i32.store (i32.const 40) (i32.const 5)) (i32.store (i32.const 44) (i32.const 176)) (i32.store (i32.const 48) (i32.const 5)) (return (i32.const 32))";
/// Grows memory past the 32 MiB default: the limiter refuses, and the host flags the frame as out of memory.
const GROW_PAST_LIMIT: &str = "(drop (memory.grow (i32.const 1000)))";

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

/// The default limits with a wall no cell reaches.
fn limits() -> Limits {
    Limits { wall_clock_ms: WALL_MS, ..Limits::default() }
}

/// Deploy `bytes` as the action `route` under `limits`; `compose_to` declares one callee and grants `compose`,
/// and `data` grants `object` (a fixture that imports it needs the grant to link).
fn deploy(rig: &Rig, route: &str, bytes: &[u8], limits: Limits, compose_to: Option<&str>, data: bool) {
    let mut o = opts(VerbKind::Action, compose_to.is_some(), data);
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
            deploy(&rig, &r, &guest(false, &format!("{} {trap}", burn())), limits(), None, false);
            let (result, charged) = run(&rig, &r);
            assert!(result.is_err(), "{n} the verb traps: {result:?}");
            if be == Be::InProc {
                assert!(matches!(result, Err(InvokeError::Trap(_))), "{n} a trap, not a fuel or wall stop: {result:?}");
            }
            assert!(charged >= MIN_BURNED, "{n} the loop burned at least {MIN_BURNED} fuel but the caller was charged {charged}");
        }
    }
}

/// A trap after the memory limiter refused a grow is answered `memory-limit`, and is still charged for the loop.
#[test]
fn a_trap_after_a_refused_memory_grow_is_charged_at_least_what_the_loop_burned() {
    for (be, stored) in combos() {
        let n = format!("[{be:?}/{stored:?}]");
        let rig = rig(be, stored);
        let r = route("grow");
        deploy(&rig, &r, &guest(false, &format!("{GROW_PAST_LIMIT} {} {OUT_OF_BOUNDS}", burn())), limits(), None, false);
        let (result, charged) = run(&rig, &r);
        assert!(result.is_err(), "{n} the verb is stopped: {result:?}");
        if be == Be::InProc {
            assert!(matches!(result, Err(InvokeError::OutOfMemory)), "{n} the refused grow classifies the trap as out of memory: {result:?}");
        }
        assert!(charged >= MIN_BURNED, "{n} the loop burned at least {MIN_BURNED} fuel but the caller was charged {charged}");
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
        deploy(&rig, &r, &guest(false, "(loop $l (br $l))"), Limits { fuel: GRANT, ..limits() }, None, false);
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
        deploy(&rig, &r, &guest(false, &format!("{} {PLAIN}", burn())), limits(), None, false);
        let (result, charged) = run(&rig, &r);
        assert_eq!(result.expect("the verb returns"), b"plain-bytes", "{n}");
        assert!(charged >= MIN_BURNED, "{n} the loop burned at least {MIN_BURNED} fuel but the caller was charged {charged}");
        assert!(charged < 150_000_000, "{n} the unused part of the 200M grant is refunded, not charged: {charged}");

        let rig = self::rig(be, stored);
        let r = route("plain");
        deploy(&rig, &r, &guest(false, PLAIN), limits(), None, false);
        let (result, charged) = run(&rig, &r);
        result.expect("the verb returns");
        assert!(charged < 100_000, "{n} a verb that does almost nothing is charged almost nothing: {charged}");
    }
}

/// Control: a verb that burns the loop and returns its own error finished cleanly, so its fuel is measured
/// and the rest refunded. A fix keyed on any error would charge the whole grant here.
#[test]
fn a_verb_that_returns_its_own_error_is_charged_what_it_burned() {
    for (be, stored) in combos() {
        let n = format!("[{be:?}/{stored:?}]");
        let rig = rig(be, stored);
        let r = route("err");
        deploy(&rig, &r, &guest(false, &format!("{} {ERR}", burn())), limits(), None, false);
        let (result, charged) = run(&rig, &r);
        assert!(result.is_err(), "{n} the verb returns an error: {result:?}");
        if be == Be::InProc {
            assert!(matches!(result, Err(InvokeError::Guest { .. })), "{n} the verb's own error: {result:?}");
        }
        assert!((MIN_BURNED..150_000_000).contains(&charged), "{n} charged what the loop burned, not the grant: {charged}");
    }
}

/// A wall-clock stop in a loop is charged at least what it burned (an epoch interrupt traps mid-loop like any
/// other, and the check does not save the counter). The grant is far past what 300 ms can burn, so the fuel
/// limit is not what ends it.
#[test]
fn a_verb_stopped_by_its_wall_is_charged_at_least_what_it_burned() {
    for (be, stored) in combos() {
        let n = format!("[{be:?}/{stored:?}]");
        let rig = rig(be, stored);
        let r = route("wall");
        let l = Limits { fuel: 50_000_000_000, wall_clock_ms: 300, ..Limits::default() };
        deploy(&rig, &r, &guest(false, "(loop $l (br $l))"), l, None, false);
        let (result, charged) = run(&rig, &r);
        assert!(result.is_err(), "{n} the verb is stopped: {result:?}");
        if be == Be::InProc {
            assert!(matches!(result, Err(InvokeError::Timeout)), "{n} stopped by the wall, not by fuel: {result:?}");
        }
        assert!(charged >= 5_000_000, "{n} 300 ms of looping burns millions of units, but the caller was charged {charged}");
    }
}

// ---- a composition tree ---------------------------------------------------------------------------------

/// A parent composes a child that burns the loop and traps, and the child's grant is below the shared budget:
/// the parent catches the trap, and the tree's quota charge includes the child's whole grant, not the stale
/// counter's remainder.
#[test]
fn a_composed_child_that_traps_after_a_loop_forfeits_its_whole_grant_to_the_quota() {
    const CHILD_GRANT: u64 = 100_000_000;
    for (be, stored) in combos() {
        let n = format!("[{be:?}/{stored:?}]");
        let rig = rig(be, stored);
        let child = route("child");
        let parent = route("parent");
        deploy(&rig, &child, &guest(false, &format!("{} {OUT_OF_BOUNDS}", burn())), Limits { fuel: CHILD_GRANT, ..limits() }, None, false);
        deploy(&rig, &parent, &composing_guest(&child), limits(), Some(&child), false);
        let (result, charged) = run(&rig, &parent);
        assert_eq!(result.unwrap_or_else(|e| panic!("{n} the parent returns the child's error code: {e:?}")), b"trap", "{n} the child ran and trapped");
        assert!(charged >= CHILD_GRANT, "{n} the child forfeits its whole {CHILD_GRANT} grant but the tree was charged {charged}");
    }
}

/// The same at default limits: the parent lends its whole remaining budget, so the child's grant is
/// `min(200M, pool)`, within a few hundred units of 200M (`reserve_fuel`). The parent still receives the child's
/// error, because the shared pool is refunded as before; only the quota charge forfeits the grant.
#[test]
fn a_composed_child_that_traps_at_default_limits_is_caught_and_charged_its_whole_grant() {
    for (be, stored) in combos() {
        let n = format!("[{be:?}/{stored:?}]");
        let rig = rig(be, stored);
        let child = route("child");
        let parent = route("parent");
        deploy(&rig, &child, &guest(false, &format!("{} {OUT_OF_BOUNDS}", burn())), limits(), None, false);
        deploy(&rig, &parent, &composing_guest(&child), limits(), Some(&child), false);
        let (result, charged) = run(&rig, &parent);
        assert_eq!(result.unwrap_or_else(|e| panic!("{n} the parent catches the trap at default limits: {e:?}")), b"trap", "{n} the child ran and trapped");
        assert!(charged >= 190_000_000, "{n} the child's grant is almost the whole 200M budget but the tree was charged {charged}");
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
        deploy(&rig, &child, &guest(false, &format!("{} {PLAIN}", burn())), limits(), None, false);
        deploy(&rig, &parent, &composing_guest(&child), limits(), Some(&child), false);
        let (result, charged) = run(&rig, &parent);
        assert_eq!(result.unwrap_or_else(|e| panic!("{n} the parent returns the child's output: {e:?}")), b"plain-bytes", "{n}");
        assert!(charged >= MIN_BURNED, "{n} the child burned at least {MIN_BURNED} fuel but the tree was charged {charged}");
        assert!(charged < 150_000_000, "{n} the unused part of the shared budget is refunded, not charged: {charged}");
    }
}

/// A guest that runs `body`, then asks WASI `output-stream.write-zeroes` for far more than the host permits. The
/// host function refuses with an ordinary error, not a wasm trap, and the call that reached it saved the fuel counter.
fn host_error_guest(body: &str) -> Vec<u8> {
    let src = format!(
        r#"(component
  (import "wasi:io/error@0.2.0" (instance $e (export "error" (type $er (sub resource)))))
  (alias export $e "error" (type $error))
  (import "wasi:io/streams@0.2.0" (instance $s
    (alias outer 1 $error (type $er))
    (export "error" (type $ee (eq $er)))
    (type $se (variant (case "last-operation-failed" (own $ee)) (case "closed")))
    (export "stream-error" (type $see (eq $se)))
    (export "output-stream" (type $os (sub resource)))
    (export "[method]output-stream.write-zeroes" (func (param "self" (borrow $os)) (param "len" u64) (result (result (error $see)))))))
  (alias export $s "output-stream" (type $out))
  (import "wasi:cli/stdout@0.2.0" (instance $so
    (alias outer 1 $out (type $o))
    (export "output-stream" (type $oe (eq $o)))
    (export "get-stdout" (func (result (own $oe))))))
  (core module $mem
    (memory (export "memory") 1)
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 4096))
  (core instance $mi (instantiate $mem))
  (core func $get (canon lower (func $so "get-stdout")))
  (core func $wr (canon lower (func $s "[method]output-stream.write-zeroes") (memory (core memory $mi "memory"))))
  (core module $m
    (import "m" "memory" (memory 1))
    (import "h" "get" (func $get (result i32)))
    (import "h" "wr" (func $wr (param i32 i64 i32)))
    (func (export "invoke") (param i32 i32) (result i32)
      {body}
      (call $wr (call $get) (i64.const 1099511627776) (i32.const 64))
      (i32.store (i32.const 0) (i32.const 0))
      (i32.store (i32.const 4) (i32.const 0))
      (i32.store (i32.const 8) (i32.const 0))
      (i32.const 0)))
  (core instance $i (instantiate $m (with "m" (instance $mi)) (with "h" (instance (export "get" (func $get)) (export "wr" (func $wr))))))
  (type $err0 (record (field "code" string) (field "message" string)))
  (export $err "invocation-error" (type $err0))
  (type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
  (func (export "invoke") (type $f)
    (canon lift (core func $i "invoke") (memory (core memory $mi "memory")) (realloc (core func $mi "realloc")))))"#
    );
    wat::parse_str(&src).expect("fixture is valid WAT")
}

/// Control: a child stopped by a host function after the loop (a stream write past the host's limit) is a
/// host-side error, not a stale counter: the call saved it, so the tree is charged what the child burned and the
/// parent, still holding fuel, receives the error.
#[test]
fn a_composed_child_stopped_by_a_host_error_after_a_loop_is_charged_what_it_burned() {
    for (be, stored) in combos() {
        let n = format!("[{be:?}/{stored:?}]");
        let rig = rig(be, stored);
        let child = route("child");
        let parent = route("parent");
        deploy(&rig, &child, &host_error_guest(&burn()), limits(), None, false);
        deploy(&rig, &parent, &composing_guest(&child), limits(), Some(&child), false);
        let (result, charged) = run(&rig, &parent);
        assert_eq!(result.unwrap_or_else(|e| panic!("{n} the parent returns the child's error code: {e:?}")), b"trap", "{n} the child ran and was stopped");
        assert!((MIN_BURNED..150_000_000).contains(&charged), "{n} charged what the child burned, not its grant: {charged}");
    }
}

// ---- a lifecycle hook -----------------------------------------------------------------------------------

/// A hook is its own tree, billed to its registrant through `debit_hook`: one that burns the loop and traps is
/// charged at least what it burned, however the write that fired it ends.
#[test]
fn a_lifecycle_hook_that_traps_after_a_loop_is_charged_to_its_registrant() {
    for (be, stored) in combos() {
        let n = format!("[{be:?}/{stored:?}]");
        let rig = rig(be, stored);
        let root = format!("tfh{}", NEXT.fetch_add(1, Ordering::SeqCst));
        let mut o = opts(VerbKind::Action, false, false);
        o.limits = limits();
        o.policy = crate::policy::Policy::default_for("alice");
        rig.exec.deploy(&format!("{root}:onChange"), &guest(false, &format!("{} {OUT_OF_BOUNDS}", burn())), o).expect("deploys the hook");
        let mut attrs = crate::store::Attrs::new();
        attrs.insert("n".into(), serde_json::json!(1));
        rig.exec.object_put(&format!("{root}/o1"), &who("alice"), attrs, None).unwrap_or_else(|e| panic!("{n} the write succeeds, the hook's trap is not its error: {e:?}"));
        let charged = rig.quotas.account_usage(&CostAccount::principal("alice")).0;
        assert!(charged >= MIN_BURNED, "{n} the hook burned at least {MIN_BURNED} fuel but its registrant was charged {charged}");
    }
}
