//! `compose.invoke-limited`: one composed call within limits its caller sets (ADR-0231). The guests are WAT components
//! and report what their call answered in their own output.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::invoke_http_tests::{guest, PLAIN};
use super::trap_fuel_refund_tests::{burn_n, deploy, limits, open_folder, rig, route, run, who, ERR};
use super::webhook_account_tests::{combos, Be, Rig, Stored};
use super::*;
use crate::http_verb::webhook::account::CostAccount;
use crate::store::MemStore;
use crate::tests::link_at_deploy_tests::opts;
use crate::tests::tree_deadline_tests::chain_component;
use std::time::{Duration, Instant};

/// A loop of `n` iterations burns 6 fuel units each.
const PER_ITERATION: u64 = 6;
/// What a caller, its call and its answer may burn besides the loops a cell counts.
const SMALL: u64 = 100_000;
/// Longer than any cell may take when the limit under test works, shorter than the waits it cuts.
const MARGIN: Duration = Duration::from_secs(6);
const SPIN: &str = "(loop $l (br $l))";

#[derive(Clone, Copy)]
enum Call {
    Plain,
    Limited { fuel: Option<u64>, wall_ms: Option<u32> },
}

fn fuel(n: u64) -> Call {
    Call::Limited { fuel: Some(n), wall_ms: None }
}
fn wall(ms: u32) -> Call {
    Call::Limited { fuel: None, wall_ms: Some(ms) }
}

/// Returns the call's output, or the code of its error.
const CODE: &str = "(i32.store (i32.const 0) (i32.const 0))
      (i32.store (i32.const 4) (i32.load (i32.const 100)))
      (i32.store (i32.const 8) (i32.load (i32.const 104)))
      (i32.const 0)";
/// Returns the message of the call's error.
const MESSAGE: &str = "(i32.store (i32.const 0) (i32.const 0))
      (i32.store (i32.const 4) (i32.load (i32.const 108)))
      (i32.store (i32.const 8) (i32.load (i32.const 112)))
      (i32.const 0)";
/// Returns what the call answered as it is, its error as an error.
const PASS_ON: &str = "(i32.const 96)";

/// Returns `Err{code: "call-limit"}` from bytes the guest writes itself.
fn forge() -> String {
    let (head, tail) = (u64::from_le_bytes(*b"call-lim"), u16::from_le_bytes(*b"it"));
    format!(
        "(i64.store (i32.const 200) (i64.const {head})) (i32.store16 (i32.const 208) (i32.const {tail}))
      (i32.store8 (i32.const 32) (i32.const 1)) (i32.store (i32.const 36) (i32.const 200)) (i32.store (i32.const 40) (i32.const 10))
      (i32.store (i32.const 44) (i32.const 200)) (i32.store (i32.const 48) (i32.const 10)) (return (i32.const 32))"
    )
}

/// A verb that runs `before`, calls `child` once and ends with `after`. The call's result is at 96.
/// It imports `object` because a callee holds no capability its caller lacks; the deploy decides the grant.
fn caller(child: &str, call: Call, before: &str, after: &str) -> Vec<u8> {
    let len = child.len();
    let (name, types, params, core, args) = match call {
        Call::Plain => ("invoke", "", "", "", String::new()),
        Call::Limited { fuel, wall_ms } => (
            "invoke-limited",
            r#"(type $l0 (record (field "fuel" (option u64)) (field "wall-ms" (option u32))))
    (export "call-limits" (type $l (eq $l0)))"#,
            r#"(param "limits" $l)"#,
            "i32 i64 i32 i32",
            format!(
                "(i32.const {}) (i64.const {}) (i32.const {}) (i32.const {})",
                fuel.is_some() as u8,
                fuel.unwrap_or(0),
                wall_ms.is_some() as u8,
                wall_ms.unwrap_or(0)
            ),
        ),
    };
    let src = format!(
        r#"(component
  (import "rest-act:plugin/object@0.1.0" (instance))
  (import "rest-act:plugin/compose@0.1.0" (instance $c
    (type $e0 (record (field "code" string) (field "message" string)))
    (export "invocation-error" (type $e (eq $e0)))
    {types}
    (export "{name}" (func (param "verb" string) (param "input" (list u8)) {params} (result (result (list u8) (error $e)))))))
  (core module $mem
    (memory (export "memory") 1)
    (global $bump (mut i32) (i32.const 4096))
    (func (export "realloc") (param i32 i32 i32 i32) (result i32)
      (local $p i32)
      (local.set $p (global.get $bump))
      (global.set $bump (i32.add (global.get $bump) (i32.and (i32.add (local.get 3) (i32.const 7)) (i32.const -8))))
      (local.get $p)))
  (core instance $mi (instantiate $mem))
  (alias export $c "{name}" (func $inv))
  (core func $inv_l (canon lower (func $inv) (memory (core memory $mi "memory")) (realloc (core func $mi "realloc"))))
  (core instance $ci (export "call" (func $inv_l)))
  (core module $m
    (import "m" "memory" (memory 1))
    (import "c" "call" (func $call (param i32 i32 i32 i32 {core} i32)))
    (data (i32.const 256) "{child}")
    (func (export "invoke") (param i32 i32) (result i32)
      {before}
      (call $call (i32.const 256) (i32.const {len}) (i32.const 0) (i32.const 0) {args} (i32.const 96))
      {after}))
  (core instance $i (instantiate $m (with "m" (instance $mi)) (with "c" (instance $ci))))
  (type $err0 (record (field "code" string) (field "message" string)))
  (export $err "invocation-error" (type $err0))
  (type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
  (func (export "invoke") (type $f)
    (canon lift (core func $i "invoke") (memory (core memory $mi "memory")) (realloc (core func $mi "realloc")))))"#
    );
    wat::parse_str(&src).expect("fixture is valid WAT")
}

/// A verb that sets `x` to `1`, on `path` at the call or on its own object (held until it succeeds), then runs `after`.
/// A refused write is its error.
fn writer(path: Option<&str>, after: &str) -> Vec<u8> {
    let (name, param, core, args) = match path {
        Some(p) => {
            ("set-at", r#"(param "path" string)"#, "i32 i32", format!("(i32.const 128) (i32.const {})", p.len()))
        }
        None => ("set", "", "", String::new()),
    };
    let path = path.unwrap_or_default();
    let src = format!(
        r#"(component
  (import "rest-act:plugin/object@0.1.0" (instance $obj
    (type $e0 (record (field "code" string) (field "message" string)))
    (export "invocation-error" (type $e (eq $e0)))
    (type $pv0 (variant (case "text" string) (case "json" string)))
    (export "property-value" (type $pv (eq $pv0)))
    (export "{name}" (func {param} (param "name" string) (param "value" $pv) (result (result (error $e)))))))
  (core module $mem
    (memory (export "memory") 1)
    (global $bump (mut i32) (i32.const 4096))
    (func (export "realloc") (param i32 i32 i32 i32) (result i32)
      (local $p i32)
      (local.set $p (global.get $bump))
      (global.set $bump (i32.add (global.get $bump) (i32.and (i32.add (local.get 3) (i32.const 7)) (i32.const -8))))
      (local.get $p)))
  (core instance $mi (instantiate $mem))
  (alias export $obj "{name}" (func $set))
  (core func $set_l (canon lower (func $set) (memory (core memory $mi "memory")) (realloc (core func $mi "realloc"))))
  (core instance $o (export "set" (func $set_l)))
  (core module $m
    (import "m" "memory" (memory 1))
    (import "o" "set" (func $set (param {core} i32 i32 i32 i32 i32 i32)))
    (data (i32.const 128) "{path}")
    (data (i32.const 256) "x1")
    (func (export "invoke") (param i32 i32) (result i32)
      (call $set {args} (i32.const 256) (i32.const 1) (i32.const 0) (i32.const 257) (i32.const 1) (i32.const 96))
      (if (i32.load8_u (i32.const 96)) (then (return (i32.const 96))))
      {after}
      (i32.const 0)))
  (core instance $i (instantiate $m (with "m" (instance $mi)) (with "o" (instance $o))))
  (type $err0 (record (field "code" string) (field "message" string)))
  (export $err "invocation-error" (type $err0))
  (type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
  (func (export "invoke") (type $f)
    (canon lift (core func $i "invoke") (memory (core memory $mi "memory")) (realloc (core func $mi "realloc")))))"#
    );
    wat::parse_str(&src).expect("fixture is valid WAT")
}

/// The code the edge serves for `e`, the same for both backends.
fn code_of(e: InvokeError) -> String {
    crate::http_util::invoke_error_parts(e).1
}

fn said(r: Result<Vec<u8>, InvokeError>) -> Result<String, String> {
    r.map(|b| String::from_utf8(b).expect("text")).map_err(code_of)
}

/// Verbs deployed on one rig, run from `root`.
struct Tree {
    rig: Rig,
    root: String,
}

impl Tree {
    /// A root that calls `leaf` within `call` and ends with `after`.
    fn pair(be: Be, stored: Stored, call: Call, after: &str, leaf: &[u8], leaf_limits: Limits) -> Tree {
        Self::pair_under(be, stored, limits(), call, "", after, leaf, leaf_limits)
    }

    #[allow(clippy::too_many_arguments)]
    fn pair_under(
        be: Be,
        stored: Stored,
        root_limits: Limits,
        call: Call,
        before: &str,
        after: &str,
        leaf: &[u8],
        leaf_limits: Limits,
    ) -> Tree {
        let rig = rig(be, stored);
        let (root, child) = (route("root"), route("leaf"));
        deploy(&rig, &child, leaf, leaf_limits, None, false);
        deploy(&rig, &root, &caller(&child, call, before, after), root_limits, Some(&child), false);
        Tree { rig, root }
    }

    /// Root calls middle within `outer` and reports the code; middle calls `leaf` within `inner` and ends with `middle`.
    fn three(be: Be, stored: Stored, outer: Call, inner: Call, middle: &str, leaf: &[u8]) -> Tree {
        let rig = rig(be, stored);
        let (root, mid, child) = (route("root"), route("middle"), route("leaf"));
        deploy(&rig, &child, leaf, limits(), None, false);
        deploy(&rig, &mid, &caller(&child, inner, "", middle), limits(), Some(&child), false);
        deploy(&rig, &root, &caller(&mid, outer, "", CODE), limits(), Some(&mid), false);
        Tree { rig, root }
    }

    fn run(&self) -> (Result<String, String>, u64, Duration) {
        let started = Instant::now();
        let (r, charged) = run(&self.rig, &self.root);
        (said(r), charged, started.elapsed())
    }
}

fn each(cell: impl Fn(Be, Stored, &str)) {
    for (be, stored) in combos() {
        cell(be, stored, &format!("[{be:?}/{stored:?}]"));
    }
}

fn is(r: &Result<String, String>, want: &str) -> bool {
    r.as_deref() == Ok(want)
}

// ---- fuel -----------------------------------------------------------------------------------------------

/// A call that passes its fuel limit ends with `call-limit`, is charged exactly the limit, and leaves its caller the rest.
#[test]
fn a_call_past_its_fuel_limit_is_call_limit_and_the_caller_goes_on() {
    const LIMIT: u64 = 5_000_000;
    const AFTER: u64 = 20_000_000;
    each(|be, stored, n| {
        let after = format!("{} {CODE}", burn_n(AFTER));
        let (r, charged, _) = Tree::pair(be, stored, fuel(LIMIT), &after, &guest(false, SPIN), limits()).run();
        assert!(is(&r, "call-limit"), "{n} {r:?}");
        let want = LIMIT + AFTER * PER_ITERATION;
        assert!((want..want + SMALL).contains(&charged), "{n} charged {charged}, wanted about {want}");
        let (r, _, _) = Tree::pair(be, stored, fuel(LIMIT), MESSAGE, &guest(false, SPIN), limits()).run();
        assert!(r.as_ref().is_ok_and(|m| m.contains("fuel")), "{n} the message names the limit: {r:?}");
    });
}

/// Fuel used by the call plus fuel handed back is the fuel lent, however the call ended: the caller then burns all
/// but a little of what is left, which it could not if the call had kept or lost any, and the account is charged the
/// sum.
#[test]
fn what_a_limited_call_does_not_use_goes_back_to_its_caller() {
    const BUDGET: u64 = 100_000_000;
    const LIMIT: u64 = 60_000_000;
    const USED: u64 = 1_000_000;
    let used = burn_n(USED);
    let ends = [
        ("returns", format!("{used} {PLAIN}"), "plain-bytes", USED * PER_ITERATION),
        ("fails", format!("{used} {ERR}"), "plain", USED * PER_ITERATION),
        ("traps", format!("{used} (unreachable)"), "trap", USED * PER_ITERATION),
        ("meets the limit", SPIN.to_string(), "call-limit", LIMIT),
    ];
    each(|be, stored, n| {
        for (what, body, want, spent) in &ends {
            let left = BUDGET - spent - SMALL;
            let after = format!("{} {CODE}", burn_n(left / PER_ITERATION));
            let root = Limits { fuel: BUDGET, ..limits() };
            let (r, charged, _) =
                Tree::pair_under(be, stored, root, fuel(LIMIT), "", &after, &guest(false, body), limits()).run();
            assert!(is(&r, want), "{n} a call that {what}: {r:?}");
            // A trap's charge also holds the fuel its run time could have hidden, so it only has a floor.
            assert!(charged >= BUDGET - SMALL - PER_ITERATION, "{n} a call that {what}: charged {charged}");
            assert!(*want == "trap" || charged <= BUDGET, "{n} a call that {what}: charged {charged} of {BUDGET}");
        }
    });
}

/// A callee that meets the fuel limit it was deployed with keeps `cpu-budget`, and so does one whose request had less
/// left than the limit.
#[test]
fn a_fuel_end_that_is_not_the_calls_own_limit_stays_cpu_budget() {
    each(|be, stored, n| {
        let own = Limits { fuel: 1_000_000, ..limits() };
        let (r, _, _) = Tree::pair(be, stored, fuel(50_000_000), CODE, &guest(false, SPIN), own).run();
        assert!(is(&r, "cpu-budget"), "{n} the callee's deployed limit: {r:?}");
        // The caller has nothing left either, so it cannot report the code: the request ends with it.
        let root = Limits { fuel: 5_000_000, ..limits() };
        let (r, charged, _) =
            Tree::pair_under(be, stored, root, fuel(50_000_000), "", CODE, &guest(false, SPIN), limits()).run();
        assert_eq!(r, Err("cpu-budget".to_string()), "{n} the request's budget");
        assert_eq!(charged, 5_000_000, "{n} the request is charged its budget");
    });
}

// ---- time -----------------------------------------------------------------------------------------------

/// A call that passes its time limit ends with `call-limit`, in a loop and in a WASI wait, and its caller goes on.
#[test]
fn a_call_past_its_time_limit_is_call_limit_and_the_caller_goes_on() {
    let spin = guest(false, SPIN);
    let wait = chain_component(8_000, 1, None, false);
    let endless = Limits { fuel: 500_000_000_000, ..limits() };
    each(|be, stored, n| {
        for (what, leaf) in [("a loop", &spin), ("a wait", &wait)] {
            let after = format!("{} {CODE}", burn_n(1_000_000));
            let (r, _, took) = Tree::pair_under(be, stored, endless, wall(300), "", &after, leaf, endless).run();
            assert!(is(&r, "call-limit"), "{n} {what}: {r:?} after {took:?}");
            assert!(took >= Duration::from_millis(250), "{n} {what}: cut before its limit ({took:?})");
            assert!(took < MARGIN, "{n} {what}: ran on past its limit ({took:?})");
        }
        let (r, _, _) = Tree::pair(be, stored, wall(300), MESSAGE, &wait, limits()).run();
        assert!(r.as_ref().is_ok_and(|m| m.contains("time")), "{n} the message names the limit: {r:?}");
    });
}

/// The account is charged for a call its time limit ended: a loop saves no fuel reading, so at least what it burned.
#[test]
fn a_call_ended_by_time_is_charged_at_least_what_it_burned() {
    let endless = Limits { fuel: 500_000_000_000, ..limits() };
    each(|be, stored, n| {
        let (r, charged, _) =
            Tree::pair_under(be, stored, endless, wall(400), "", CODE, &guest(false, SPIN), endless).run();
        assert!(is(&r, "call-limit"), "{n} {r:?}");
        assert!(charged >= 10_000_000, "{n} a loop of 400 ms was charged {charged}");
    });
}

/// A callee past its own wall, and a call the request's deadline ended, keep `timeout`.
#[test]
fn a_time_end_that_is_not_the_calls_own_limit_stays_timeout() {
    let wait = chain_component(8_000, 1, None, false);
    each(|be, stored, n| {
        let own = Limits { wall_clock_ms: 300, ..limits() };
        let (r, _, took) = Tree::pair(be, stored, wall(5_000), CODE, &wait, own).run();
        assert!(is(&r, "timeout"), "{n} the callee's deployed wall: {r:?} after {took:?}");
        let (r, _, took) = Tree::pair_under(be, stored, own, wall(5_000), "", CODE, &wait, limits()).run();
        assert_eq!(r, Err("timeout".to_string()), "{n} the request's wall, after {took:?}");
        assert!(took < MARGIN, "{n} ran on past the request's wall ({took:?})");
    });
}

/// With both limits set, the one that is met first ends the call, and the message names it.
#[test]
fn with_both_limits_the_first_one_met_ends_the_call() {
    let (spin, wait) = (guest(false, SPIN), chain_component(8_000, 1, None, false));
    each(|be, stored, n| {
        for (word, fuel, wall_ms, leaf) in [("fuel", 1_000_000, 8_000, &spin), ("time", 100_000_000, 300, &wait)] {
            let call = Call::Limited { fuel: Some(fuel), wall_ms: Some(wall_ms) };
            let (r, _, _) = Tree::pair(be, stored, call, CODE, leaf, limits()).run();
            assert!(is(&r, "call-limit"), "{n} {word}: {r:?}");
            let (r, _, _) = Tree::pair(be, stored, call, MESSAGE, leaf, limits()).run();
            assert!(r.as_ref().is_ok_and(|m| m.contains(word)), "{n} {word}: {r:?}");
        }
    });
}

/// The epoch stops a frame a little before its deadline when the time left is no whole number of ticks. That end is
/// still the call's own limit.
#[test]
fn a_time_limit_between_two_ticks_is_call_limit_every_time() {
    let endless = Limits { fuel: 500_000_000_000, ..limits() };
    let t = Tree::pair_under(Be::InProc, Stored::Mem, endless, wall(11), "", CODE, &guest(false, SPIN), endless);
    for i in 0..60 {
        // Each run ends on a tick, so the pause moves the start of the next one across a whole tick.
        std::thread::sleep(Duration::from_micros(170 * i));
        let (r, _, _) = t.run();
        assert!(is(&r, "call-limit"), "run {i}: {r:?}");
    }
}

/// Fuel the time-ended call did not burn is its caller's again. The account is charged for the call as for any timeout,
/// and that charge does not come out of the caller's fuel, so the account can owe more than the budget.
#[test]
fn a_call_ended_by_time_leaves_its_caller_the_fuel_it_did_not_burn() {
    const BUDGET: u64 = 100_000_000;
    let wait = chain_component(8_000, 1, None, false);
    let after = format!("{} {CODE}", burn_n((BUDGET - 10 * SMALL) / PER_ITERATION));
    each(|be, stored, n| {
        let root = Limits { fuel: BUDGET, ..limits() };
        let call = Call::Limited { fuel: Some(60_000_000), wall_ms: Some(300) };
        let (r, charged, _) = Tree::pair_under(be, stored, root, call, "", &after, &wait, limits()).run();
        assert!(is(&r, "call-limit"), "{n} {r:?}");
        assert!(charged >= BUDGET - 11 * SMALL, "{n} charged {charged}");

        let large = Limits { fuel: 2_000_000_000, ..limits() };
        let after = format!("{} {CODE}", burn_n(1_500_000_000 / PER_ITERATION));
        let (r, charged, _) =
            Tree::pair_under(be, stored, large, wall(50), "", &after, &guest(false, SPIN), large).run();
        assert!(is(&r, "call-limit"), "{n} a loop: {r:?}");
        assert!(charged > large.fuel, "{n} a loop: charged {charged}");
    });
}

// ---- nesting -------------------------------------------------------------------------------------------

/// A limit inside a limit only tightens: a larger one below leaves the outer in force, and a smaller one ends only
/// the inner call.
#[test]
fn nested_limits_take_the_smaller() {
    let (spin, wait) = (guest(false, SPIN), chain_component(8_000, 1, None, false));
    each(|be, stored, n| {
        for (what, outer, larger, smaller, leaf) in [
            ("fuel", fuel(20_000_000), fuel(100_000_000), fuel(1_000_000), &spin),
            ("time", wall(3_000), wall(6_000), wall(200), &wait),
        ] {
            // The middle marks its answer, so an outer `call-limit` is not the inner one it returned.
            let marked = format!("(i32.store8 (i32.load (i32.const 100)) (i32.const 67)) {CODE}");
            let (r, _, took) = Tree::three(be, stored, outer, larger, &marked, leaf).run();
            assert!(is(&r, "call-limit"), "{n} {what}, larger below: {r:?} after {took:?}");
            assert!(took < MARGIN, "{n} {what}: {took:?}");
            let (r, _, _) = Tree::three(be, stored, outer, smaller, &marked, leaf).run();
            assert!(is(&r, "Call-limit"), "{n} {what}, smaller below: the middle goes on: {r:?}");
        }
    });
}

/// The limit covers what the callee calls: a grandchild that uses it up ends the call with `call-limit`, also when the
/// middle hands on the error it got.
#[test]
fn a_grandchild_that_uses_up_the_limit_ends_the_call_with_call_limit() {
    let (spin, wait) = (guest(false, SPIN), chain_component(8_000, 1, None, false));
    each(|be, stored, n| {
        for (what, outer, leaf) in [("fuel", fuel(5_000_000), &spin), ("time", wall(300), &wait)] {
            for (how, middle) in [("catches", CODE), ("passes on", PASS_ON)] {
                let (r, _, took) = Tree::three(be, stored, outer, Call::Plain, middle, leaf).run();
                assert!(is(&r, "call-limit"), "{n} {what}, a middle that {how}: {r:?} after {took:?}");
            }
        }
    });
}

// ---- the code ------------------------------------------------------------------------------------------

/// A verb that returns the `call-limit` it was given answers `cpu-budget` or `timeout`, by the limit that ended its call: to
/// a caller, and to the client when it is the root.
#[test]
fn a_call_limit_passed_on_becomes_the_limits_own_code() {
    let (spin, wait) = (guest(false, SPIN), chain_component(8_000, 1, None, false));
    each(|be, stored, n| {
        for (call, leaf, want) in [(fuel(1_000_000), &spin, "cpu-budget"), (wall(200), &wait, "timeout")] {
            let (r, _, _) = Tree::three(be, stored, Call::Plain, call, PASS_ON, leaf).run();
            assert!(is(&r, want), "{n} to its caller: {r:?}");
            let (r, _, _) = Tree::pair(be, stored, call, PASS_ON, leaf, limits()).run();
            assert_eq!(r, Err(want.to_string()), "{n} to the client");
        }
    });
}

/// After two calls that met different limits, a returned `call-limit` takes the code of the last one.
#[test]
fn a_call_limit_passed_on_takes_the_code_of_the_last_limit_met() {
    let endless = Limits { fuel: 500_000_000_000, ..limits() };
    let by_fuel = "(i32.const 1) (i64.const 1000000) (i32.const 0) (i32.const 0)";
    let by_time = "(i32.const 0) (i64.const 0) (i32.const 1) (i32.const 200)";
    each(|be, stored, n| {
        for (first, second, want) in [(by_fuel, wall(200), "timeout"), (by_time, fuel(1_000_000), "cpu-budget")] {
            let rig = rig(be, stored);
            let (root, child) = (route("root"), route("leaf"));
            deploy(&rig, &child, &guest(false, SPIN), endless, None, false);
            let before = format!(
                "(call $call (i32.const 256) (i32.const {}) (i32.const 0) (i32.const 0) {first} (i32.const 96))",
                child.len()
            );
            deploy(&rig, &root, &caller(&child, second, &before, PASS_ON), endless, Some(&child), false);
            assert_eq!(said(run(&rig, &root).0), Err(want.to_string()), "{n}");
        }
    });
}

/// A verb that raises `call-limit` without having been given one is refused as a forgery, whether another verb of the tree
/// was given one or not.
#[test]
fn a_forged_call_limit_is_invalid_input() {
    let spin = guest(false, SPIN);
    each(|be, stored, n| {
        let forger = guest(false, &forge());
        let (r, _, _) = Tree::pair(be, stored, fuel(50_000_000), CODE, &forger, limits()).run();
        assert!(is(&r, "invalid-input"), "{n} to its caller: {r:?}");
        let rig = rig(be, stored);
        let lone = route("forger");
        deploy(&rig, &lone, &forger, limits(), None, false);
        assert_eq!(said(run(&rig, &lone).0), Err("invalid-input".to_string()), "{n} to the client");
        // A call that ended well gives nothing to pass on.
        let (r, _, _) = Tree::pair(be, stored, fuel(50_000_000), &forge(), &guest(false, PLAIN), limits()).run();
        assert_eq!(r, Err("invalid-input".to_string()), "{n} after a call that ended well");
        // The middle was given one and caught it; its caller was not, and forges.
        let (root, mid, leaf) = (route("root"), route("middle"), route("leaf"));
        deploy(&rig, &leaf, &spin, limits(), None, false);
        deploy(&rig, &mid, &caller(&leaf, fuel(1_000_000), "", CODE), limits(), Some(&leaf), false);
        deploy(&rig, &root, &caller(&mid, Call::Plain, "", &forge()), limits(), Some(&mid), false);
        assert_eq!(said(run(&rig, &root).0), Err("invalid-input".to_string()), "{n} beside a real one");
    });
}

/// Without a member, or with a zero, the call fails with `invalid-input` and nothing runs. The grant and the declared
/// edge are asked first, as by `invoke`.
#[test]
fn an_empty_or_zero_limit_is_invalid_input_and_runs_nothing() {
    const BURN: u64 = 1_000_000;
    let leaf = guest(false, &format!("{} {PLAIN}", burn_n(BURN)));
    each(|be, stored, n| {
        for (fuel, wall_ms) in [(None, None), (Some(0), None), (None, Some(0)), (Some(0), Some(5)), (Some(5), Some(0))]
        {
            let call = Call::Limited { fuel, wall_ms };
            let (r, charged, _) = Tree::pair(be, stored, call, CODE, &leaf, limits()).run();
            assert!(is(&r, "invalid-input"), "{n} {fuel:?} {wall_ms:?}: {r:?}");
            assert!(charged < BURN, "{n} {fuel:?} {wall_ms:?}: the callee ran, charged {charged}");
        }
        let rig = rig(be, stored);
        let (root, child) = (route("root"), route("leaf"));
        deploy(&rig, &child, &leaf, limits(), None, false);
        deploy(&rig, &root, &caller(&child, fuel(0), "", CODE), limits(), Some("other:run"), false);
        assert!(is(&said(run(&rig, &root).0), "not-declared"), "{n} an undeclared edge");
    });
}

/// A call through a `*:name` edge takes limits as an exact one does, and a call within its limits answers as `invoke`.
#[test]
fn a_pattern_edge_and_a_call_within_its_limits_run_as_invoke() {
    each(|be, stored, n| {
        let both = Call::Limited { fuel: Some(50_000_000), wall_ms: Some(5_000) };
        for (what, call, body, want) in
            [("within", both, PLAIN, "plain-bytes"), ("over", fuel(1_000_000), SPIN, "call-limit")]
        {
            let rig = rig(be, stored);
            let (root, child) = (route("root"), route("leaf"));
            deploy(&rig, &child, &guest(false, body), limits(), None, false);
            deploy(&rig, &root, &caller(&child, call, "", CODE), limits(), Some("*:run"), false);
            let r = said(run(&rig, &root).0);
            assert!(is(&r, want), "{n} {what}: {r:?}");
        }
    });
}

// ---- effects -------------------------------------------------------------------------------------------

/// What the callee committed before its limit stays; what it held is dropped.
#[test]
fn a_committed_write_stays_and_a_held_one_is_dropped() {
    each(|be, stored, n| {
        for held in [false, true] {
            let rig = rig(be, stored);
            let (root, child) = (route("root"), route("leaf"));
            let object = if held { split_route(&child).0.to_string() } else { format!("{}x", split_route(&child).0) };
            let leaf = writer((!held).then_some(object.as_str()), SPIN);
            deploy(&rig, &child, &leaf, limits(), None, true);
            // The callee's object grant narrows to its caller's.
            deploy(&rig, &root, &caller(&child, fuel(5_000_000), "", CODE), limits(), Some(&child), true);
            let r = said(run(&rig, &root).0);
            assert!(is(&r, "call-limit"), "{n} held={held}: {r:?}");
            let stored = rig.exec.object_get(&object, &who("erin")).is_some_and(|a| a.contains_key("x"));
            assert_eq!(stored, !held, "{n} held={held}");
        }
    });
}

/// A hook that a write of the call fires runs within the call's time on its registrant's fuel. Cut there, it leaves a
/// log line with its name.
#[test]
fn a_hook_of_the_call_is_cut_at_the_calls_deadline_and_logged() {
    use tracing_subscriber::layer::SubscriberExt as _;
    each(|be, stored, n| {
        let layer = crate::telemetry::test_capture::CaptureLayer::new();
        let _g = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
        let rig = rig(be, stored);
        let (root, child) = (route("root"), route("leaf"));
        let folder = split_route(&child).0.split('/').next().unwrap().to_string();
        open_folder(&rig, &folder);
        let object = format!("{folder}/hooked");
        let mut o = opts(VerbKind::Action, false, false);
        o.limits = Limits { fuel: 500_000_000_000, ..limits() };
        o.policy = crate::policy::Policy::default_for("bob");
        rig.exec.deploy(&format!("{object}:onCreate"), &guest(false, SPIN), o).expect("deploys the hook");
        let endless = Limits { fuel: 500_000_000_000, ..limits() };
        deploy(&rig, &child, &writer(Some(&object), SPIN), endless, None, true);
        deploy(&rig, &root, &caller(&child, wall(1_500), "", CODE), endless, Some(&child), true);
        let started = Instant::now();
        let r = said(run(&rig, &root).0);
        let took = started.elapsed();
        assert!(is(&r, "call-limit"), "{n} {r:?} after {took:?}");
        assert!(took < MARGIN, "{n} the hook ran on past the call's deadline ({took:?})");
        let billed = rig.quotas.account_usage(&CostAccount::principal("bob")).0;
        assert!(billed > 0, "{n} the hook did not run");
        // A worker's log lines go to its own stderr.
        if be == Be::InProc {
            let lines: Vec<String> = layer.events().iter().filter_map(|e| e.fields.get("message").cloned()).collect();
            let line = format!("{object}:onCreate");
            assert!(lines.iter().any(|l| l.contains(&line) && l.contains("not fired")), "{n} {lines:?}");
        }
    });
}

// ---- native verbs and the deadline host calls read ------------------------------------------------------

/// Everything a callee waits in reads one of two clocks: the frame's wall (WASI waits, model calls) and the thread's
/// tree deadline (compile waits, store scans, hooks). Both end by the call's limit, and the caller's are back after it.
#[test]
fn every_clock_of_the_callee_ends_by_the_calls_limit() {
    let ends = Arc::new(Mutex::new(Vec::new()));
    let exec = WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor");
    let tree_end = || CURRENT_DEADLINE.with(|c| c.borrow().as_ref().and_then(|d| d.work_end()));
    let seen = ends.clone();
    exec.register_native_verb(
        "cl/leaf:run",
        native_spec(None),
        Arc::new(move |ctx: &mut NativeCtx| {
            seen.lock_safe().push((Instant::now(), ctx.wall().deadline, tree_end()));
            Ok(Vec::new())
        }),
    );
    let seen = ends.clone();
    exec.register_native_verb(
        "cl/root:run",
        native_spec(Some("cl/leaf:run")),
        Arc::new(move |ctx: &mut NativeCtx| {
            ctx.compose_limited("cl/leaf:run", Vec::new(), CallLimits { fuel: None, wall_ms: Some(2_000) })?;
            seen.lock_safe().push((Instant::now(), ctx.wall().deadline, tree_end()));
            Ok(Vec::new())
        }),
    );
    exec.invoke("cl/root:run", None, &who("erin"), Vec::new()).expect("runs");
    let ends = ends.lock_safe();
    let (now, frame, tree) = ends[0];
    for (what, end) in [("wall", frame), ("tree deadline", tree)] {
        let left = end.expect("a deadline") - now;
        assert!(left <= Duration::from_millis(2_100), "the callee's {what} is {left:?} away");
    }
    let (now, _, tree) = ends[1];
    assert!(tree.expect("a deadline") - now > Duration::from_secs(5), "the caller has its own deadline back");
}

fn native_spec(callee: Option<&str>) -> NativeVerbSpec {
    let mut s = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("anonymous"));
    s.granted_compose = callee.is_some();
    s.allowed_calls.extend(callee.map(str::to_string));
    s.limits = limits();
    s
}

/// A native verb limits a call with `NativeCtx::compose_limited`, and its error passes on as a guest's does.
#[test]
fn a_native_verb_limits_a_call() {
    let exec = WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor");
    exec.deploy("cl/spin:run", &guest(false, SPIN), opts(VerbKind::Action, false, false)).expect("deploys");
    for (limits, want, passed) in [
        (CallLimits { fuel: Some(1_000_000), wall_ms: None }, "call-limit", "cpu-budget"),
        (CallLimits { fuel: None, wall_ms: Some(1) }, "call-limit", "timeout"),
        (CallLimits { fuel: None, wall_ms: None }, "invalid-input", "invalid-input"),
    ] {
        let got = Arc::new(Mutex::new(String::new()));
        let seen = got.clone();
        exec.register_native_verb(
            "cl/native:run",
            native_spec(Some("cl/spin:run")),
            Arc::new(move |ctx: &mut NativeCtx| {
                let r = ctx.compose_limited("cl/spin:run", Vec::new(), limits);
                *seen.lock_safe() = r.as_ref().err().map(|e| e.code.clone()).unwrap_or_default();
                r
            }),
        );
        let r = exec.invoke("cl/native:run", None, &who("erin"), Vec::new()).map_err(code_of);
        assert_eq!(*got.lock_safe(), want, "{limits:?}");
        assert_eq!(r, Err(passed.to_string()), "{limits:?}");
    }
}
