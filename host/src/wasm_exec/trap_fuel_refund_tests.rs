//! A frame whose guest call ends in a wasm trap is charged on the tenant quota what it measured plus what its
//! stale leftover could hide, capped by the most fuel its run time can burn (ADR-0022).
//!
//! Cranelift keeps the fuel counter in a register and writes it back to the store only at calls, returns,
//! `unreachable` and out-of-gas (the epoch check does not write it back), so after a trap in a call-free loop
//! the store still reads almost the whole grant. A refund computed from it would hand back fuel the verb burned
//! and evade the per-tenant fuel quota. The cap keeps an instant trap from forfeiting its whole grant.
//!
//! Each cell runs on three backends: in-process over Mem, in-process over Fs, and process isolation over Fs,
//! where the worker's measure is what the parent debits. The fixtures are call-free loops over locals only, so
//! nothing in the guest flushes the counter before the stop; a fixture that stops with `unreachable` would pass
//! on a broken host and prove nothing (only the instant-trap cell wants that exact stop).
//!
//! The split: the quota also charges a trapped frame its capped forfeit, while the shared invocation pool still
//! takes the stale refund, so a parent receives a trapping child's error. A stop by a host function, or a verb's
//! own error, comes after a call that saved the counter, so it is charged what it burned.
//!
//! The elapsed time the cap uses leaves out other trees that ran inside the frame, compose children and the
//! lifecycle hooks a write fires, since each is billed for its own run; `a_hook_run_inside_a_frame_is_not_part_of_the_frames_forfeit`
//! pins the hook side.
//!
//! The cap rests on a rate no loop can beat; `no_call_free_loop_burns_fuel_faster_than_half_the_ceiling` pins it.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::invoke_http_tests::{guest, PLAIN};
use super::webhook_account_tests::{combos, Be, Rig, Stored};
use super::*;
use crate::http_verb::webhook::account::CostAccount;
use crate::http_verb::webhook::account_tests::lookup;
use crate::quota::Quotas;
use crate::tests::link_at_deploy_tests::opts;
use crate::Executor;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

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
    burn_n(LOOP_ITERATIONS)
}
pub(super) fn burn_n(n: u64) -> String {
    format!("(local.set 0 (i32.const {n})) (loop $l (local.set 0 (i32.sub (local.get 0) (i32.const 1))) (br_if $l (local.get 0)))")
}
/// A load past the end of memory, from an address the loop's result decides.
const OUT_OF_BOUNDS: &str = "(drop (i32.load (i32.add (local.get 0) (i32.const -16))))";
/// An integer divide by a zero the loop's result decides.
const DIVIDE_BY_ZERO: &str = "(drop (i32.div_u (i32.const 1) (local.get 0)))";
/// Returns `Err{code: "plain", message: "plain"}` through the return area at 32, clear of the output at 64.
pub(super) const ERR: &str = "(i32.store8 (i32.const 32) (i32.const 1)) (i32.store (i32.const 36) (i32.const 176)) (i32.store (i32.const 40) (i32.const 5)) (i32.store (i32.const 44) (i32.const 176)) (i32.store (i32.const 48) (i32.const 5)) (return (i32.const 32))";
/// Grows memory past the 32 MiB default: the limiter refuses, and the host flags the frame as out of memory.
const GROW_PAST_LIMIT: &str = "(drop (memory.grow (i32.const 1000)))";

pub(super) fn who(s: &str) -> Principal {
    Principal { subject: Some(s.into()), ..Default::default() }
}

/// A fuel cap no cell reaches: it turns the ledger on, so the tally is kept.
pub(super) fn quotas() -> Quotas {
    Quotas::from_lookup(&lookup(&[("RESTACT_QUOTA_FUEL", "1000000000000000")]))
}

pub(super) fn route(object: &str) -> String {
    format!("tf{}/{object}:run", NEXT.fetch_add(1, Ordering::SeqCst))
}

/// The default limits with a wall no cell reaches.
pub(super) fn limits() -> Limits {
    Limits { wall_clock_ms: WALL_MS, ..Limits::default() }
}

/// Deploy `bytes` as the action `route` under `limits`; `compose_to` declares one callee and grants `compose`,
/// and `data` grants `object` (a fixture that imports it needs the grant to link).
pub(super) fn deploy(rig: &Rig, route: &str, bytes: &[u8], limits: Limits, compose_to: Option<&str>, data: bool) {
    let mut o = opts(VerbKind::Action, compose_to.is_some(), data);
    o.limits = limits;
    if let Some(callee) = compose_to {
        o.allowed_calls.insert(callee.to_string());
    }
    rig.exec.deploy(route, bytes, o).expect("deploys");
}

/// One call of `route` as erin, and the fuel her ledger was charged for it. Every cell builds a fresh rig, so
/// the tally holds this call alone.
pub(super) fn run(rig: &Rig, route: &str) -> (Result<Vec<u8>, InvokeError>, u64) {
    let r = rig.exec.invoke(route, None, &who("erin"), Vec::new());
    (r, rig.quotas.tally(&CostAccount::principal("erin")).0)
}

pub(super) fn rig(be: Be, stored: Stored) -> Rig {
    Rig::new(be, stored, quotas())
}

/// A folder at `root` that hands public read down, so a hook runs for objects its registrant did not write.
pub(super) fn open_folder(rig: &Rig, root: &str) {
    let policy = r#"{"read":["public"],"write":["public"],"delete":["owner"],"inherit":["read"]}"#;
    let attrs = crate::store::Attrs::from([("$policy".to_string(), serde_json::json!(policy))]);
    rig.exec.object_put(root, &who("folder"), attrs, None).expect("plant the folder");
}

/// A parent that composes `child` and returns the code of the child's error, or the child's output when it
/// succeeds. Its allocator never reuses memory, so the code survives the message being written after it.
fn composing_guest(child: &str) -> Vec<u8> {
    composing_guest_calls(child, 1, false)
}

/// The same parent calling `child` `calls` times; with `then_trap` it ends in `unreachable` instead of returning.
fn composing_guest_calls(child: &str, calls: usize, then_trap: bool) -> Vec<u8> {
    let len = child.len();
    let invoke = format!("(call $invoke (i32.const 128) (i32.const {len}) (i32.const 0) (i32.const 0) (i32.const 96))")
        .repeat(calls);
    let tail = if then_trap {
        "(unreachable)"
    } else {
        "(i32.store (i32.const 0) (i32.const 0))
      (i32.store (i32.const 4) (i32.load (i32.const 100)))
      (i32.store (i32.const 8) (i32.load (i32.const 104)))
      (i32.const 0)"
    };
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
      {invoke}
      {tail}))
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
                assert!(
                    matches!(result, Err(InvokeError::VerbFailed(ref f)) if f.code() == "trap"),
                    "{n} a trap, not a fuel or wall stop: {result:?}"
                );
            }
            assert!(
                charged >= MIN_BURNED,
                "{n} the loop burned at least {MIN_BURNED} fuel but the caller was charged {charged}"
            );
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
        deploy(
            &rig,
            &r,
            &guest(false, &format!("{GROW_PAST_LIMIT} {} {OUT_OF_BOUNDS}", burn())),
            limits(),
            None,
            false,
        );
        let (result, charged) = run(&rig, &r);
        assert!(result.is_err(), "{n} the verb is stopped: {result:?}");
        if be == Be::InProc {
            assert!(
                matches!(result, Err(InvokeError::OutOfMemory)),
                "{n} the refused grow classifies the trap as out of memory: {result:?}"
            );
        }
        assert!(
            charged >= MIN_BURNED,
            "{n} the loop burned at least {MIN_BURNED} fuel but the caller was charged {charged}"
        );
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

/// A verb that traps at once on a huge grant is charged for the time it ran, not the grant. `unreachable` saves the
/// counter, so the reading is exact and nothing is left to forfeit but the cap, which an instant trap barely
/// earns. Without the cap such a trap forfeits its whole grant, and a tree of them bills a caller far past its call.
#[test]
fn an_instant_trap_at_a_huge_grant_is_charged_far_less_than_the_grant() {
    const GRANT: u64 = 50_000_000_000;
    for (be, stored) in combos() {
        let n = format!("[{be:?}/{stored:?}]");
        let rig = rig(be, stored);
        let r = route("instant");
        deploy(&rig, &r, &guest(false, "(unreachable)"), Limits { fuel: GRANT, ..limits() }, None, false);
        let (result, charged) = run(&rig, &r);
        assert!(result.is_err(), "{n} the verb traps: {result:?}");
        if be == Be::InProc {
            assert!(
                matches!(result, Err(InvokeError::VerbFailed(ref f)) if f.code() == "trap"),
                "{n} a trap, not a fuel or wall stop: {result:?}"
            );
        }
        assert!(
            charged < GRANT / 2,
            "{n} an instant trap ran for microseconds but the caller was charged {charged} of its {GRANT} grant"
        );
    }
}

/// The cap's rate: a call-free loop of each shape runs for 50 to 200 ms, and the fuel it burned over the time it
/// took stays under half the ceiling, at the fastest of three runs. Slow hardware lowers the rate, so this fails
/// only on a machine far faster than the one the ceiling was measured on, which is the alarm it is for. The rates
/// print under `--nocapture`.
#[test]
fn no_call_free_loop_burns_fuel_faster_than_half_the_ceiling() {
    let counted = |n: u64, work: &str| {
        format!("(local.set 0 (i32.const {n})) (loop $l {work} (local.set 0 (i32.sub (local.get 0) (i32.const 1))) (br_if $l (local.get 0)))")
    };
    let mut adds = String::from("(local.get 1)");
    for _ in 0..8 {
        adds = format!("(i32.add {adds} (i32.const 3))");
    }
    let shapes: [(&str, String); 4] = [
        ("empty countdown", String::new()),
        ("i32.add chain", format!("(local.set 1 {adds})")),
        ("local.get/local.set shuffles", "(local.set 1 (local.get 0)) ".repeat(8)),
        (
            "i32.load/i32.store",
            "(i32.store (i32.const 512) (i32.add (i32.load (i32.const 512)) (i32.const 1))) ".repeat(4),
        ),
    ];
    let ceiling_per_ns = FUEL_PER_US_CEILING as f64 / 1_000.0;
    for (what, work) in shapes {
        let rig = rig(Be::InProc, Stored::Mem);
        let mut last = 0;
        // One timed call: the fuel it was charged and the nanoseconds it took.
        let mut time = |n: u64| {
            let r = route("rate");
            deploy(
                &rig,
                &r,
                &guest(false, &counted(n, &work)),
                Limits { fuel: 50_000_000_000, ..limits() },
                None,
                false,
            );
            let started = Instant::now();
            let (result, total) = run(&rig, &r);
            let took = started.elapsed().as_nanos().max(1) as f64;
            result.unwrap_or_else(|e| panic!("[{what}] the loop returns: {e:?}"));
            let burned = total - last;
            last = total;
            (burned, took)
        };
        // Grow the count until one call runs for at least 50 ms; the loop counter is an i32.
        let mut n: u64 = 1_000_000;
        loop {
            let (_, took) = time(n);
            if took >= 50e6 || n >= i32::MAX as u64 {
                break;
            }
            n = ((n as f64 * (100e6 / took).clamp(2.0, 16.0)) as u64).min(i32::MAX as u64);
        }
        let peak = (0..3).map(|_| time(n)).map(|(burned, took)| burned as f64 / took).fold(0.0, f64::max);
        eprintln!("rate [{what}]: {peak:.2} fuel/ns over {n} iterations (ceiling {ceiling_per_ns:.2})");
        assert!(peak > 0.0, "[{what}] the loop burned fuel");
        assert!(peak < ceiling_per_ns / 2.0, "[{what}] burned {peak:.2} fuel/ns, over half the {ceiling_per_ns:.2} ceiling: re-measure per ADR-0022 item 12 (run this test with --nocapture, take the highest peak printed, set FUEL_PER_US_CEILING to about 3.3x it in fuel per microsecond, and update the measured figures in the ADR)");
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
        assert!(
            charged >= MIN_BURNED,
            "{n} the loop burned at least {MIN_BURNED} fuel but the caller was charged {charged}"
        );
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
        assert!(
            (MIN_BURNED..150_000_000).contains(&charged),
            "{n} charged what the loop burned, not the grant: {charged}"
        );
    }
}

/// A wall-clock stop in a loop is charged at least what it burned (an epoch interrupt traps mid-loop like any
/// other, and the check does not save the counter) and at most what its run time can burn, not its grant. The
/// grant is far past what 100 ms can burn, so the fuel limit is not what ends it, and the bound is under the grant
/// so it can fail. Under isolation the bound is on
/// the worker's own run time, the one the frame measures.
#[test]
fn a_verb_stopped_by_its_wall_is_charged_at_least_what_it_burned() {
    for (be, stored) in combos() {
        let n = format!("[{be:?}/{stored:?}]");
        let rig = rig(be, stored);
        let r = route("wall");
        let l = Limits { fuel: 100_000_000_000, wall_clock_ms: 50, ..Limits::default() };
        deploy(&rig, &r, &guest(false, "(loop $l (br $l))"), l, None, false);
        let (result, charged) = run(&rig, &r);
        assert!(result.is_err(), "{n} the verb is stopped: {result:?}");
        if be == Be::InProc {
            assert!(matches!(result, Err(InvokeError::Timeout)), "{n} stopped by the wall, not by fuel: {result:?}");
        }
        assert!(
            charged >= 5_000_000,
            "{n} 50 ms of looping burns millions of units, but the caller was charged {charged}"
        );
        let most = fuel_burnable_in(Duration::from_millis(l.wall_clock_ms + 500));
        assert!(
            charged <= most,
            "{n} a wall stop is charged for its run time, not its {} grant: {charged} over {most}",
            l.fuel
        );
    }
}

/// A verb that starts while the ticker is behind gets its whole wall: the ticks still owed come from before its start.
/// Every guest call, composed call, hook and deploy-time check arms its deadline in the one place this goes through.
#[test]
fn a_verb_that_starts_while_the_ticker_is_behind_is_not_stopped_early() {
    let store: Arc<dyn VerbStore> = Arc::new(crate::store::MemStore::new());
    let mut exec = WasmtimeExecutor::new(store).expect("executor");
    let r = route("behind");
    let spin = guest(false, "(loop $l (br $l))");
    let mut o = opts(VerbKind::Action, false, false);
    o.limits = Limits { fuel: 100_000_000_000, wall_clock_ms: 50, ..Limits::default() };
    Executor::deploy(&exec, &r, &spin, o).expect("deploys");
    exec.ctx.epoch = Arc::new(super::lifecycle::EpochClock::overdue(Duration::from_millis(400)));
    let started = Instant::now();
    let result = Executor::invoke(&exec, &r, None, &who("alice"), Vec::new());
    let ran = started.elapsed();
    assert!(matches!(result, Err(InvokeError::Timeout)), "stopped by its wall: {result:?}");
    // Far over its own 50 ms, and with room for what the engine's real ticker owes at the start.
    assert!(ran >= Duration::from_millis(300), "the 40 ticks owed at its start are not its own: it ran {ran:?}");
}

// ---- a composition tree ---------------------------------------------------------------------------------

/// A parent composes a child that burns the loop and traps, and the child's grant is below the shared budget:
/// the parent catches the trap, and the tree is charged at least what the child burned, not the stale counter's
/// remainder. The charge is the child's measure plus its capped forfeit, so it is not asserted to reach the grant.
#[test]
fn a_composed_child_that_traps_after_a_loop_is_charged_at_least_what_it_burned() {
    const CHILD_GRANT: u64 = 100_000_000;
    for (be, stored) in combos() {
        let n = format!("[{be:?}/{stored:?}]");
        let rig = rig(be, stored);
        let child = route("child");
        let parent = route("parent");
        deploy(
            &rig,
            &child,
            &guest(false, &format!("{} {OUT_OF_BOUNDS}", burn())),
            Limits { fuel: CHILD_GRANT, ..limits() },
            None,
            false,
        );
        deploy(&rig, &parent, &composing_guest(&child), limits(), Some(&child), false);
        let ctx = Arc::new(crate::request::RequestContext::new("POST", Vec::new()));
        let (result, charged) = crate::request::with_request(ctx.clone(), || run(&rig, &parent));
        assert!(ctx.measured_fuel.get().is_none(), "{n} a caught trap still makes the total an estimate");
        assert_eq!(
            result.unwrap_or_else(|e| panic!("{n} the parent returns the child's error code: {e:?}")),
            b"trap",
            "{n} the child ran and trapped"
        );
        assert!(
            charged >= MIN_BURNED,
            "{n} the child burned at least {MIN_BURNED} fuel but the tree was charged {charged}"
        );
    }
}

/// The same at default limits: the parent lends its whole remaining budget, so the child's grant is
/// `min(200M, pool)`, within a few hundred units of 200M (`reserve_fuel`). The parent still receives the child's
/// error, because the shared pool is refunded as before, and the tree is charged at least what the child burned.
#[test]
fn a_composed_child_that_traps_at_default_limits_is_caught_and_charged_at_least_what_it_burned() {
    for (be, stored) in combos() {
        let n = format!("[{be:?}/{stored:?}]");
        let rig = rig(be, stored);
        let child = route("child");
        let parent = route("parent");
        deploy(&rig, &child, &guest(false, &format!("{} {OUT_OF_BOUNDS}", burn())), limits(), None, false);
        deploy(&rig, &parent, &composing_guest(&child), limits(), Some(&child), false);
        let (result, charged) = run(&rig, &parent);
        assert_eq!(
            result.unwrap_or_else(|e| panic!("{n} the parent catches the trap at default limits: {e:?}")),
            b"trap",
            "{n} the child ran and trapped"
        );
        assert!(
            charged >= MIN_BURNED,
            "{n} the child burned at least {MIN_BURNED} fuel but the tree was charged {charged}"
        );
    }
}

/// A parent catches two trapping children, then traps. Its forfeit is capped by its own run time, not its children's,
/// so the tree is charged about the two children's grants; counting their time again would double that, past the
/// 1.5x bound. That run time is wall time, so the bound leaves `CHILD_GRANT / 120` ns (about 133 ms) of parent stall.
#[test]
fn a_parent_that_traps_after_catching_trapping_children_is_not_charged_their_time_again() {
    const CHILD_GRANT: u64 = 16_000_000_000;
    // About 3.6G fuel and 400 ms of looping per child.
    const CHILD_ITERATIONS: u64 = 600_000_000;
    // One deadline over both loops (an isolation worker clamps it to its own kill timeout), so a starved box does not
    // turn the parent's trap into a wall stop.
    const TREE_WALL_MS: u64 = 120_000;
    for (be, stored) in combos() {
        let n = format!("[{be:?}/{stored:?}]");
        let rig = rig(be, stored);
        let child = route("child");
        let parent = route("parent");
        deploy(
            &rig,
            &child,
            &guest(false, &format!("{} {OUT_OF_BOUNDS}", burn_n(CHILD_ITERATIONS))),
            Limits { fuel: CHILD_GRANT, wall_clock_ms: TREE_WALL_MS, ..limits() },
            None,
            false,
        );
        deploy(
            &rig,
            &parent,
            &composing_guest_calls(&child, 2, true),
            Limits { fuel: 2 * CHILD_GRANT, wall_clock_ms: TREE_WALL_MS, ..limits() },
            Some(&child),
            false,
        );
        let (result, charged) = run(&rig, &parent);
        assert!(result.is_err(), "{n} the parent traps after the children: {result:?}");
        if be == Be::InProc {
            assert!(
                matches!(result, Err(InvokeError::VerbFailed(ref f)) if f.code() == "trap"),
                "{n} the parent's own trap, not a fuel or wall stop: {result:?}"
            );
        }
        assert!(
            charged >= 6 * CHILD_ITERATIONS,
            "{n} the children burned at least {} fuel but the tree was charged {charged}",
            6 * CHILD_ITERATIONS
        );
        assert!(
            charged < 3 * CHILD_GRANT,
            "{n} the parent's instant trap was charged the children's time again: {charged} over {}",
            3 * CHILD_GRANT
        );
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
        let ctx = Arc::new(crate::request::RequestContext::new("POST", Vec::new()));
        let (result, charged) = crate::request::with_request(ctx.clone(), || run(&rig, &parent));
        assert_eq!(ctx.measured_fuel.get().map(|m| m.units), Some(charged), "{n} report the whole tree");
        assert_eq!(
            result.unwrap_or_else(|e| panic!("{n} the parent returns the child's output: {e:?}")),
            b"plain-bytes",
            "{n}"
        );
        assert!(
            charged >= MIN_BURNED,
            "{n} the child burned at least {MIN_BURNED} fuel but the tree was charged {charged}"
        );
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
        let ctx = Arc::new(crate::request::RequestContext::new("POST", Vec::new()));
        let (result, charged) = crate::request::with_request(ctx.clone(), || run(&rig, &parent));
        assert!(ctx.measured_fuel.get().is_none(), "{n} a caught host trap also suppresses the report");
        assert_eq!(
            result.unwrap_or_else(|e| panic!("{n} the parent returns the child's error code: {e:?}")),
            b"trap",
            "{n} the child ran and was stopped"
        );
        assert!(
            (MIN_BURNED..150_000_000).contains(&charged),
            "{n} charged what the child burned, not its grant: {charged}"
        );
    }
}

// ---- a lifecycle hook -----------------------------------------------------------------------------------

/// A hook is its own tree, billed to its registrant through `debit_hook`: one that burns the loop and traps is
/// charged at least what it burned, however the write that fired it ends. The first write of an object fires
/// `onCreate`, so the hook sits on the object the write creates.
#[test]
fn a_lifecycle_hook_that_traps_after_a_loop_is_charged_to_its_registrant() {
    for (be, stored) in combos() {
        let n = format!("[{be:?}/{stored:?}]");
        let rig = rig(be, stored);
        let root = format!("tfh{}", NEXT.fetch_add(1, Ordering::SeqCst));
        open_folder(&rig, &root);
        let mut o = opts(VerbKind::Action, false, false);
        o.limits = limits();
        o.policy = crate::policy::Policy::default_for("alice");
        rig.exec
            .deploy(&format!("{root}/o1:onCreate"), &guest(false, &format!("{} {OUT_OF_BOUNDS}", burn())), o)
            .expect("deploys the hook");
        // Bob writes; alice only registered the hook, and is the one charged for it.
        let mut attrs = crate::store::Attrs::new();
        attrs.insert("n".into(), serde_json::json!(1));
        rig.exec
            .object_put(&format!("{root}/o1"), &who("bob"), attrs, None)
            .unwrap_or_else(|e| panic!("{n} the write succeeds, the hook's trap is not its error: {e:?}"));
        let charged = rig.quotas.account_usage(&CostAccount::principal("alice")).0;
        assert!(
            charged >= MIN_BURNED,
            "{n} the hook burned at least {MIN_BURNED} fuel but its registrant was charged {charged}"
        );
        let writer = rig.quotas.account_usage(&CostAccount::principal("bob")).0;
        assert_eq!(writer, 0, "{n} the writer is not charged for a hook another principal registered: {writer}");
    }
}

// ---- another tree inside a frame ------------------------------------------------------------------------

/// A guest that writes `path` (property `x`, text `1`) through `object.set-at`, then traps with `unreachable`. It
/// imports nothing else, so it deploys with the data grant alone.
fn write_then_trap_guest(path: &str) -> Vec<u8> {
    let len = path.len();
    let src = format!(
        r#"(component
  (import "rest-act:plugin/object@0.1.0" (instance $obj
    (type $e0 (record (field "code" string) (field "message" string)))
    (export "invocation-error" (type $e (eq $e0)))
    (type $pv0 (variant (case "text" string) (case "json" string)))
    (export "property-value" (type $pv (eq $pv0)))
    (export "set-at" (func (param "path" string) (param "name" string) (param "value" $pv) (result (result (error $e)))))))
  (core module $mem
    (memory (export "memory") 1)
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 4096))
  (core instance $mi (instantiate $mem))
  (alias export $obj "set-at" (func $setat))
  (core func $setat_l (canon lower (func $setat) (memory (core memory $mi "memory")) (realloc (core func $mi "realloc"))))
  (core instance $o (export "set-at" (func $setat_l)))
  (core module $m
    (import "m" "memory" (memory 1))
    (import "o" "set-at" (func $setat (param i32 i32 i32 i32 i32 i32 i32 i32)))
    (data (i32.const 128) "{path}")
    (data (i32.const 256) "x")
    (data (i32.const 260) "1")
    (func (export "invoke") (param i32 i32) (result i32)
      (call $setat (i32.const 128) (i32.const {len}) (i32.const 256) (i32.const 1) (i32.const 0) (i32.const 260) (i32.const 1) (i32.const 96))
      (unreachable)))
  (core instance $i (instantiate $m (with "m" (instance $mi)) (with "o" (instance $o))))
  (type $err0 (record (field "code" string) (field "message" string)))
  (export $err "invocation-error" (type $err0))
  (type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
  (func (export "invoke") (type $f)
    (canon lift (core func $i "invoke") (memory (core memory $mi "memory")) (realloc (core func $mi "realloc")))))"#
    );
    wat::parse_str(&src).expect("fixture is valid WAT")
}

/// A write fires another principal's hook inside the writer's frame; the hook runs for a second, then the writer
/// traps at once. The writer's forfeit is capped by its own run time, which leaves the hook's second out: the hook
/// is its own tree, billed to its registrant. Counting it would forfeit the writer's whole grant to the quota.
#[test]
fn a_hook_run_inside_a_frame_is_not_part_of_the_frames_forfeit() {
    const GRANT: u64 = 100_000_000_000;
    for (be, stored) in combos() {
        let n = format!("[{be:?}/{stored:?}]");
        let rig = rig(be, stored);
        let root = format!("tfw{}", NEXT.fetch_add(1, Ordering::SeqCst));
        open_folder(&rig, &root);
        let object = format!("{root}/o1");
        let mut o = opts(VerbKind::Action, false, false);
        o.limits = Limits { fuel: GRANT, wall_clock_ms: 1_000, ..Limits::default() };
        o.policy = crate::policy::Policy::default_for("bob");
        rig.exec
            .deploy(&format!("{object}:onCreate"), &guest(false, "(loop $l (br $l))"), o)
            .expect("deploys the hook");
        let writer = format!("{root}/w:run");
        deploy(&rig, &writer, &write_then_trap_guest(&object), Limits { fuel: GRANT, ..limits() }, None, true);
        let (result, charged) = run(&rig, &writer);
        assert!(
            matches!(&result, Err(InvokeError::VerbFailed(f)) if f.code() == "trap") || be != Be::InProc,
            "{n} the writer traps after its write: {result:?}"
        );
        let hook_charged = rig.quotas.account_usage(&CostAccount::principal("bob")).0;
        assert!(
            hook_charged > GRANT / 2,
            "{n} the hook ran to its wall and its registrant was charged {hook_charged}: the write did not fire it"
        );
        assert!(
            charged < GRANT / 2,
            "{n} the writer ran for milliseconds but was charged {charged} of its {GRANT} grant"
        );
    }
}

/// A worker sends each trapped frame's forfeit to its parent so a kill can charge it. Two children loop and trap
/// under a parent that catches them: the figures reported are the two forfeits the tree was charged, one each, and
/// what remains of the charge is the pool's measure of a few instructions.
#[test]
fn a_tree_of_trapping_children_reports_exactly_the_forfeits_it_charged() {
    const CHILD_GRANT: u64 = 100_000_000;
    let rig = rig(Be::InProc, Stored::Mem);
    let child = route("child");
    let parent = route("parent");
    deploy(
        &rig,
        &child,
        &guest(false, &format!("{} {OUT_OF_BOUNDS}", burn())),
        Limits { fuel: CHILD_GRANT, ..limits() },
        None,
        false,
    );
    deploy(&rig, &parent, &composing_guest_calls(&child, 2, false), limits(), Some(&child), false);
    crate::frames::tests_forfeits::start();
    let (result, charged) = run(&rig, &parent);
    let reported = crate::frames::tests_forfeits::take();
    assert!(result.is_ok(), "the parent catches both traps: {result:?}");
    assert_eq!(reported.len(), 2, "one forfeit per trapped child: {reported:?}");
    assert!(reported.iter().all(|f| *f >= MIN_BURNED), "each child burned the loop before it trapped: {reported:?}");
    let sum: u64 = reported.iter().sum();
    assert!(charged >= sum, "the charge includes every reported forfeit: {charged} under {sum}");
    assert!(
        charged - sum < MIN_BURNED,
        "what the charge holds beyond the forfeits is only the pool's small measure: {charged} against {sum}"
    );
}

/// A hook a write fires is its own tree, billed to its registrant, so its trap's forfeit is not the caller's and is
/// never reported to the parent. The writer traps at once, so what it reports is far below the hook's.
#[test]
fn a_hook_that_traps_inside_a_request_reports_nothing() {
    const GRANT: u64 = 100_000_000_000;
    let rig = rig(Be::InProc, Stored::Mem);
    let root = format!("tfr{}", NEXT.fetch_add(1, Ordering::SeqCst));
    open_folder(&rig, &root);
    let object = format!("{root}/o1");
    let mut o = opts(VerbKind::Action, false, false);
    o.limits = Limits { fuel: GRANT, wall_clock_ms: 1_000, ..Limits::default() };
    o.policy = crate::policy::Policy::default_for("bob");
    rig.exec.deploy(&format!("{object}:onCreate"), &guest(false, "(loop $l (br $l))"), o).expect("deploys the hook");
    let writer = format!("{root}/w:run");
    deploy(&rig, &writer, &write_then_trap_guest(&object), Limits { fuel: GRANT, ..limits() }, None, true);
    crate::frames::tests_forfeits::start();
    let (result, _charged) = run(&rig, &writer);
    let reported = crate::frames::tests_forfeits::take();
    assert!(
        matches!(&result, Err(InvokeError::VerbFailed(f)) if f.code() == "trap"),
        "the writer traps after its write: {result:?}"
    );
    let hook_charged = rig.quotas.account_usage(&CostAccount::principal("bob")).0;
    assert!(
        hook_charged > GRANT / 2,
        "the hook ran to its wall and trapped, so it had a forfeit to report: {hook_charged}"
    );
    assert!(reported.iter().sum::<u64>() < GRANT / 2, "the hook's forfeit was reported as the request's: {reported:?}");
}

#[test]
fn delegated_compute_evidence_is_bounded_and_version_specific() {
    let mut defs = super::MeasuredDefinitions::default();
    for i in 0..256 {
        assert!(defs.record(&format!("p/{i}:run"), "a"));
    }
    assert!(defs.record("p/0:run", "a"));
    assert!(!defs.record("p/0:run", "b"));
    assert!(!defs.record("p/256:run", "a"));

    let mut defs = super::MeasuredDefinitions::default();
    for i in 0..4 {
        let route = format!("{}{i}:run", "x".repeat(16 * 1024 - 6));
        assert!(defs.record(&route, "a"));
    }
    assert!(!defs.record("another:run", "b"));
}
