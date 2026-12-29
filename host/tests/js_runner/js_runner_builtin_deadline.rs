//! A host that meters no fuel (an in-process jco driver) stops a script at its deadline by trapping
//! in its `monotonic-clock.now` import, so the JS runner must read the clock at least once per
//! bounded amount of fuel even while a native QuickJS builtin (string search, BigInt arithmetic, a
//! huge array-like loop) runs. The real `js_runner.wasm` runs under wasmtime with a shadowed `now`
//! that records the store's fuel on each read; fuel is only the safety net, so a runner that never
//! reads the clock ends out of fuel instead of hanging. Skipped when the runner is not built; a
//! panic under `RESTACT_REQUIRE_JS=1` (the pattern of `js_runner_clock_poll.rs`).
use wasmtime::component::{Linker, Val};
use wasmtime::{Store, StoreContextMut, Trap};
use wasmtime_wasi::{ResourceTable, WasiCtx, WasiCtxView, WasiView};

use crate::js_runner_support;
use js_runner_support::{pinned_wasi, shared, Shared};

/// Safety-net fuel: far above any bound, so only a stalled run reaches it.
const FUEL: u64 = 1_500_000_000;
/// The fuel allowed between two consecutive clock reads (the bound `js_runner_clock_poll.rs` uses).
const MAX_GAP_FUEL: u64 = 10_000_000;
/// The runner's `MIN_FUEL_PER_TICK` (examples/js-runner/src/lib.rs): the fuel a tick must cost on the
/// cheapest legitimate workload, so the tick cap cannot cut a verb off before its fuel.
const MIN_FUEL_PER_TICK: u64 = 250_000;
/// Steady-state gaps the floor check needs; fewer means the run proved nothing about it.
const MIN_STEADY_GAPS: usize = 20;
/// Reads after the `log('hot')` marker at which the deadline tests end the instance.
const DEADLINE_READS: u64 = 20;
/// Runs the clock-poll warm-up so today's runner has read the clock before the hot code starts.
const WARMUP: &str = "for (var k = 0; k < 300000; k++) {} ";

struct St {
    wasi: WasiCtx,
    table: ResourceTable,
    /// Remaining fuel at each clock read.
    reads: Vec<u64>,
    /// `reads.len()` when the script called `log`.
    marker: Option<usize>,
    /// End the call at this many reads after the marker.
    deadline_after_marker: Option<u64>,
    /// Calls of `log('cb')`, the marker a script's hook callbacks use.
    callbacks: u32,
}
impl WasiView for St {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView { ctx: &mut self.wasi, table: &mut self.table }
    }
}

#[derive(Debug)]
struct Deadline;
impl std::fmt::Display for Deadline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("test deadline in the clock import")
    }
}
impl std::error::Error for Deadline {}

enum Outcome {
    OutOfFuel,
    Deadline,
    Other(String),
}
impl std::fmt::Display for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Outcome::OutOfFuel => f.write_str("out of fuel"),
            Outcome::Deadline => f.write_str("ended by the clock import"),
            Outcome::Other(s) => write!(f, "other: {s}"),
        }
    }
}
struct Run {
    /// How the call ended: the component's return value (`{:?}`) or the trap.
    answer: String,
    callbacks: u32,
    outcome: Outcome,
    reads: Vec<u64>,
    marker: Option<usize>,
    /// Fuel the whole call spent.
    fuel_used: u64,
}

fn run(sh: &Shared, script: &str, deadline_after_marker: Option<u64>) -> Run {
    run_with_ticks(sh, script, deadline_after_marker, None)
}

/// `run` under an embedder's interrupt-tick cap (`RESTACT_JS_MAX_TICKS`, the runner's own bound).
fn run_with_ticks(sh: &Shared, script: &str, deadline_after_marker: Option<u64>, ticks: Option<u32>) -> Run {
    run_with_fuel(sh, script, deadline_after_marker, ticks, FUEL)
}

fn run_with_fuel(sh: &Shared, script: &str, deadline_after_marker: Option<u64>, ticks: Option<u32>, fuel: u64) -> Run {
    let mut linker = Linker::<St>::new(&sh.engine);
    wasmtime_wasi::p2::add_to_linker_sync(&mut linker).unwrap();
    linker.allow_shadowing(true);
    linker
        .instance("wasi:clocks/monotonic-clock@0.2.12")
        .unwrap()
        .func_wrap("now", |mut c: StoreContextMut<'_, St>, (): ()| -> wasmtime::Result<(u64,)> {
            let fuel = c.get_fuel()?;
            let st = c.data_mut();
            st.reads.push(fuel);
            if let (Some(m), Some(n)) = (st.marker, st.deadline_after_marker) {
                if (st.reads.len() - m) as u64 >= n {
                    return Err(wasmtime::Error::new(Deadline));
                }
            }
            Ok((st.reads.len() as u64,))
        })
        .unwrap();
    linker.allow_shadowing(false);
    linker
        .instance("rest-act:plugin/host@0.1.0")
        .unwrap()
        .func_new("log", |mut c, _ty, args, _res| {
            let st = c.data_mut();
            if matches!(args.last(), Some(Val::String(s)) if s == "cb") {
                st.callbacks += 1;
            } else {
                st.marker = Some(st.reads.len());
            }
            Ok(())
        })
        .unwrap();
    linker.define_unknown_imports_as_traps(&sh.component).unwrap();

    let mut wasi = pinned_wasi();
    if let Some(t) = ticks {
        wasi.env("RESTACT_JS_MAX_TICKS", t.to_string());
    }
    let st = St {
        wasi: wasi.build(),
        table: ResourceTable::new(),
        reads: Vec::new(),
        marker: None,
        deadline_after_marker,
        callbacks: 0,
    };
    let mut store = Store::new(&sh.engine, st);
    store.set_fuel(fuel).unwrap();
    let instance = linker.instantiate(&mut store, &sh.component).expect("instantiate runner");
    let invoke = instance.get_func(&mut store, "invoke").expect("runner exports invoke");
    let mut frame = vec![0x52, 0x41, 0x01];
    frame.extend_from_slice(&(script.len() as u32).to_le_bytes());
    frame.extend_from_slice(script.as_bytes());
    let payload = Val::List(frame.into_iter().map(Val::U8).collect());
    let mut out = [Val::Bool(false)];
    let outcome = match invoke.call(&mut store, &[payload], &mut out) {
        Ok(()) => Outcome::Other(format!("returned {:?}", out[0])),
        Err(e) if e.downcast_ref::<Deadline>().is_some() => Outcome::Deadline,
        Err(e) => match e.downcast_ref::<Trap>() {
            Some(Trap::OutOfFuel) => Outcome::OutOfFuel,
            _ => Outcome::Other(format!("{e:?}")),
        },
    };
    let fuel_used = fuel - store.get_fuel().unwrap_or(0);
    let st = store.into_data();
    let answer = outcome.to_string();
    Run { answer, callbacks: st.callbacks, outcome, reads: st.reads, marker: st.marker, fuel_used }
}

/// Largest fuel gap between consecutive reads, plus the tail from the last read to the end of the
/// run (remaining fuel 0 when it ran out). The head, up to the first read, is excluded.
fn max_gap(r: &Run) -> u64 {
    let mut gaps: Vec<u64> = r.reads.windows(2).map(|w| w[0] - w[1]).collect();
    if let (Some(last), Outcome::OutOfFuel) = (r.reads.last(), &r.outcome) {
        gaps.push(*last);
    }
    gaps.into_iter().max().unwrap_or(0)
}

/// Smallest fuel gap between consecutive reads once the hot code is running: the gap that spans the
/// `log('hot')` marker (it mixes warm-up fuel) and the tail are excluded.
fn steady_gaps(r: &Run) -> Vec<u64> {
    let from = r.marker.unwrap_or(0);
    r.reads.windows(2).skip(from).map(|w| w[0] - w[1]).collect()
}

fn hot(name: &str, body: &str) {
    hot_with_floor(name, body, MIN_FUEL_PER_TICK);
}

/// `hot`, with the floor a tick must cost: ADR-0182 D3 asks 500k fuel (50 fuel per unit) of loops that call a
/// builtin on a tiny input, so a verb that does so cannot reach the tick cap before its fuel.
fn hot_with_floor(name: &str, body: &str, floor: u64) {
    hot_checked(name, body, floor, true);
}

/// `hot_with_floor`, with the ceiling optional: a cell whose loop is over it before the site is called (the call's
/// allocation, which no poll charges: #1490) asserts the floor and the run to the fuel limit only.
fn hot_checked(name: &str, body: &str, floor: u64, ceiling: bool) {
    let Some(sh) = shared() else { return };
    let r = run(sh, &format!("function invoke(i){{ {WARMUP}log('hot'); {body} }}"), None);
    assert!(r.marker.is_some(), "{name}: the log('hot') marker never fired ({})", r.outcome);
    assert!(
        matches!(r.outcome, Outcome::OutOfFuel),
        "{name}: expected the script to run until the fuel safety net, got: {}",
        r.outcome
    );
    assert!(!r.reads.is_empty(), "{name}: the shadowed clock import was never called");
    let gap = max_gap(&r);
    // Calibration record: run with --nocapture to read the spread per cell.
    eprintln!(
        "gaps {name}: min {} max {gap} over {} reads",
        steady_gaps(&r).iter().min().copied().unwrap_or(0),
        r.reads.len()
    );
    assert!(
        !ceiling || gap <= MAX_GAP_FUEL,
        "{name}: max gap {gap} fuel between clock reads exceeds {MAX_GAP_FUEL} ({} reads, {})",
        r.reads.len(),
        r.outcome
    );
    // An over-charging patch passes the bound above; the floor catches it.
    let gaps = steady_gaps(&r);
    // A call that is heavy outside the site leaves few ticks in the fuel limit.
    let need = if ceiling { MIN_STEADY_GAPS } else { MIN_STEADY_GAPS / 2 };
    assert!(gaps.len() >= need, "{name}: only {} steady-state gaps, too few to check the floor", gaps.len());
    let low = gaps.iter().min().copied().unwrap_or(0);
    assert!(
        low >= floor,
        "{name}: a gap of {low} fuel between clock reads is under the {floor} floor \
         (legitimate builtin work is charged faster than interpreted work)"
    );
}

/// `hot`, for a victim whose build is interpreted code of its own: the build's gaps are the interpreter's, not the
/// builtin's, so the ceiling and the floor are read from the reads after the `log('hot')` marker, with the build before it.
fn hot_after_setup(name: &str, setup: &str, body: &str) {
    hot_after_setup_under(name, setup, body, MAX_GAP_FUEL);
}

/// `hot_after_setup` with the ceiling given, for a cell that holds one stretch the engine copies in a single realloc (restactd#1578).
fn hot_after_setup_under(name: &str, setup: &str, body: &str, ceiling: u64) {
    let Some(sh) = shared() else { return };
    let r = run(sh, &format!("function invoke(i){{ {WARMUP}{setup} log('hot'); {body} }}"), None);
    assert!(r.marker.is_some(), "{name}: the log('hot') marker never fired ({})", r.outcome);
    assert!(
        matches!(r.outcome, Outcome::OutOfFuel),
        "{name}: expected the script to run until the fuel safety net, got: {}",
        r.outcome
    );
    let mut gaps = steady_gaps(&r);
    if let Some(last) = r.reads.last() {
        gaps.push(*last);
    }
    let gap = gaps.iter().max().copied().unwrap_or(0);
    eprintln!("gaps {name}: min {} max {gap} over {} reads", gaps.iter().min().copied().unwrap_or(0), r.reads.len());
    assert!(
        gap <= ceiling,
        "{name}: max gap {gap} fuel between clock reads exceeds {ceiling} ({} reads, {})",
        r.reads.len(),
        r.outcome
    );
    assert!(gaps.len() >= MIN_STEADY_GAPS, "{name}: only {} steady-state gaps, too few to check the floor", gaps.len());
    let low = gaps[..gaps.len() - 1].iter().min().copied().unwrap_or(0);
    assert!(
        low >= MIN_FUEL_PER_TICK,
        "{name}: a gap of {low} fuel between clock reads is under the {MIN_FUEL_PER_TICK} floor"
    );
}

/// `hot` with its own ceiling, for a cell the generic one cannot tell from a wrong charge.
fn hot_under(name: &str, body: &str, bound: u64) {
    let Some(sh) = shared() else { return };
    let r = run(sh, &format!("function invoke(i){{ {WARMUP}log('hot'); {body} }}"), None);
    assert!(
        matches!(r.outcome, Outcome::OutOfFuel),
        "{name}: expected the script to run until the fuel safety net, got: {}",
        r.outcome
    );
    let gap = max_gap(&r);
    assert!(gap <= bound, "{name}: max gap {gap} fuel between clock reads exceeds {bound} ({} reads)", r.reads.len());
}

/// The ceiling of a cell that holds one realloc's copy of a buffer of megabytes (restactd#1578; ADR-0182, Named cost rows and controls): the copy
/// is charged after it, not split.
const REALLOC_RESIDUAL_GAP_FUEL: u64 = 20_000_000;

macro_rules! hot_setup_residual_cases {
    ($($name:ident => $setup:expr, $body:expr;)*) => {$(
        fn $name() { hot_after_setup_under(stringify!($name), $setup, $body, REALLOC_RESIDUAL_GAP_FUEL); }
    )*};
}

macro_rules! hot_setup_cases {
    ($($name:ident => $setup:expr, $body:expr;)*) => {$(
        fn $name() { hot_after_setup(stringify!($name), $setup, $body); }
    )*};
}

// These build their object before the measured loop: the build's own gaps are 14 to 36M whatever the call does (the same build
// with no call reads the same maximum; the interpreter's property adds are charged below what they cost), so they are not
// the call's gap.
hot_setup_cases! {
    json_stringify_100k_properties_in_a_loop => "var o = {}; for (var k = 0; k < 100000; k++) o['k' + k] = 1;", "for (;;) { JSON.stringify(o); }";
    json_stringify_replacer_array_of_32k_keys_in_a_loop => "var o = {}, ks = []; for (var k = 0; k < 32768; k++) { o['k' + k] = 1; ks.push('k' + k); }", "for (;;) { JSON.stringify(o, ks); }";
    json_stringify_getters_in_a_loop => "var o = {}, g = function () { return 1; }; for (var k = 0; k < 50000; k++) Object.defineProperty(o, 'k' + k, { get: g, enumerable: true });", "for (;;) { JSON.stringify(o); }";
    json_stringify_to_json_members_in_a_loop => "var o = {}, t = { toJSON: function () { return 1; } }; for (var k = 0; k < 50000; k++) o['k' + k] = t;", "for (;;) { JSON.stringify(o); }";
    json_stringify_with_indent_in_a_loop => "var o = {}; for (var k = 0; k < 100000; k++) o['k' + k] = 1;", "for (;;) { JSON.stringify(o, null, 2); }";
}

// The name list is one stretch of tens of millions of fuel at 200k properties; what stays above the ceiling there is the free of
// the dropped result array or iterator, one stretch of a huge object (#1489), so the cells stop at the size the free fits in.
hot_setup_cases! {
    object_keys_50k_properties_in_a_loop => "var o = {}; for (var k = 0; k < 50000; k++) o['k' + k] = 1;", "for (;;) { Object.keys(o); }";
    for_in_30k_properties_in_a_loop => "var o = {}; for (var k = 0; k < 30000; k++) o['k' + k] = 1;", "for (;;) { for (var q in o) {} }";
    object_entries_5k_properties_in_a_loop => "var o = {}; for (var k = 0; k < 5000; k++) o['k' + k] = 1;", "for (;;) { Object.entries(o); }";
    object_values_20k_properties_in_a_loop => "var o = {}; for (var k = 0; k < 20000; k++) o['k' + k] = 1;", "for (;;) { Object.values(o); }";
}

// The array-index names are sorted before they are listed, and the sort is a native call that only its own compares can stop.
hot_setup_cases! {
    object_keys_30k_integer_keys_in_a_loop => "var o = {}; for (var k = 0; k < 30000; k++) o[k] = 1;", "for (;;) { Object.keys(o); }";
    for_in_30k_integer_keys_in_a_loop => "var o = {}; for (var k = 0; k < 30000; k++) o[k] = 1;", "for (;;) { for (var q in o) { break; } }";
    for_in_50k_integer_keys_in_a_loop => "var o = {}; for (var k = 0; k < 50000; k++) o[k] = 1;", "for (;;) { for (var q in o) { break; } }";
    json_stringify_30k_integer_keys_in_a_loop => "var o = {}; for (var k = 0; k < 30000; k++) o[k] = 1;", "for (;;) { JSON.stringify(o); }";
    json_stringify_60k_integer_keys_in_a_loop => "var o = {}; for (var k = 0; k < 60000; k++) o[k] = 1;", "for (;;) { JSON.stringify(o); }";
}

// A separator or a localized element is copied once an element, and a long one is a long copy: wide text widens the buffer and
// costs the most a character.
hot_setup_cases! {
    typedarray_join_long_narrow_separator_in_a_loop => "var u = new Uint8Array(100), s = 'a'.repeat(50000);", "for (;;) { u.join(s); }";
    typedarray_join_long_wide_separator_in_a_loop => "var u = new Uint8Array(1000), s = String.fromCharCode(256).repeat(1000);", "for (;;) { u.join(s); }";
    typedarray_join_few_elements_with_a_huge_wide_separator_in_a_loop => "var u = new Uint8Array(40), s = String.fromCharCode(256).repeat(100000);", "for (;;) { u.join(s); }";
    typedarray_to_locale_string_long_results_in_a_loop => "var u = new Uint8Array(500), r = 'a'.repeat(20000); Number.prototype.toLocaleString = function () { return r; };", "for (;;) { u.toLocaleString(); }";
    typedarray_to_locale_string_wide_results_in_a_loop => "var u = new Uint8Array(2000), r = String.fromCharCode(256).repeat(2000); Number.prototype.toLocaleString = function () { return r; };", "for (;;) { u.toLocaleString(); }";
}

// Atomics: each operation is constant work, so the loop around it must keep reading the clock, and none may block.
hot_setup_cases! {
    atomics_add_in_a_loop => "var a = new Int32Array(new SharedArrayBuffer(8));", "for (;;) { Atomics.add(a, 0, 1); }";
    atomics_bigint_compare_exchange_in_a_loop => "var a = new BigInt64Array(new SharedArrayBuffer(8));", "for (;;) { Atomics.compareExchange(a, 0, 0n, 1n); }";
    atomics_notify_in_a_loop => "var a = new Int32Array(new SharedArrayBuffer(8));", "for (;;) { Atomics.notify(a, 0); }";
    atomics_pause_in_a_loop => "", "for (;;) { Atomics.pause(); }";
}
// Building the TypeError costs over the ceiling whatever threw it (`try_throw` in POLL-INVENTORY.md).
fn atomics_wait_refused_in_a_loop() {
    hot_checked(
        "atomics_wait_refused_in_a_loop",
        "var a = new Int32Array(new SharedArrayBuffer(8)); for (;;) { try { Atomics.wait(a, 0, 0); } catch (e) {} }",
        MIN_FUEL_PER_TICK,
        false,
    );
}

fn deadline(name: &str, body: &str) {
    let Some(sh) = shared() else { return };
    let r = run(sh, &format!("function invoke(i){{ {WARMUP}log('hot'); {body} }}"), Some(DEADLINE_READS));
    assert!(r.marker.is_some(), "{name}: the log('hot') marker never fired ({})", r.outcome);
    assert!(
        matches!(r.outcome, Outcome::Deadline),
        "{name}: the clock import's error must end the call within {DEADLINE_READS} reads of the builtin \
         starting, got: {} ({} reads, {} after the marker)",
        r.outcome,
        r.reads.len(),
        r.reads.len() - r.marker.unwrap_or(0)
    );
}

/// A string of 2**bits 'a's built by doubling concatenation, not by `repeat`: once `repeat` polls, a victim built with it
/// would trip in its own setup under a tick cap, and a cell would answer `cpu-budget` without reaching the builtin.
macro_rules! big {
    ($bits:literal) => {
        concat!("(function () { var s = 'a'; while (s.length < (1 << ", $bits, ")) s = s + s; return s; })()")
    };
}

macro_rules! hot_cases {
    ($($name:ident => $body:expr;)*) => {$(
        fn $name() { hot(stringify!($name), $body); }
    )*};
}

hot_cases! {
    string_indexof_in_a_loop => "var s = 'a'.repeat(1 << 23); for (;;) { s.indexOf('b'); }";
    string_indexof_quadratic => "('a'.repeat(1 << 22)).indexOf('a'.repeat((1 << 21) - 1) + 'b');";
    // The needle's mismatch is its last char: a leading 'b' mismatches at once and the search is linear.
    string_lastindexof_quadratic => "('a'.repeat(1 << 22)).lastIndexOf('a'.repeat((1 << 21) - 1) + 'b');";
    string_split_quadratic => "('a'.repeat(1 << 22)).split('a'.repeat((1 << 21) - 1) + 'b');";
    string_repeat_in_a_loop => "for (;;) { 'xy'.repeat(1000000).length; }";
    array_join_in_a_loop => "var a = []; for (var i = 0; i < 100000; i++) a.push(i); for (;;) { a.join(','); }";
    json_parse_in_a_loop => "var t = JSON.stringify(Array(120000).fill(1)); for (;;) { JSON.parse(t); }";
    bigint_multiply => "var a = (1n << 480000n) - 1n; for (;;) { a * a; }";
    bigint_divide => "var a = (1n << 1000000n) - 1n, b = (1n << 500000n) + 1n; for (;;) { a / b; }";
    bigint_to_string => "var a = (1n << 1000000n) - 1n; for (;;) { a.toString(); }";
    bigint_parse => "var t = '9'.repeat(300000); for (;;) { BigInt(t); }";
    arraylike_copywithin => "Array.prototype.copyWithin.call({ length: 2 ** 53 - 1 }, 0, 1);";
    arraylike_reverse => "Array.prototype.reverse.call({ length: 2 ** 53 - 1 });";
    arraylike_splice => "Array.prototype.splice.call({ length: 2 ** 53 - 1 }, 0, 1);";
    typedarray_set_from_arraylike => "var u = new Uint8Array(1 << 20); for (;;) { u.set({ length: 1 << 20 }); }";
    string_normalize => r"('a' + '̣́'.repeat(1 << 16)).normalize('NFD');";
    sort_of_aliased_long_strings => "var s = 'a'.repeat(1 << 20); var a = Array(4096).fill(s); for (;;) { a.slice().sort(); }";
    // A dividend shorter than the divisor divides nothing, but both operands are copied and three blocks allocated.
    bigint_divide_small_by_huge => "var a = 5n, b = (1n << 1000000n) + 1n; for (;;) { a / b; }";
    bigint_remainder_small_by_huge => "var a = 5n, b = (1n << 1000000n) + 1n; for (;;) { a % b; }";
    bigint_remainder_mid_by_huge => "var a = (1n << 500000n) + 7n, b = (1n << 1000000n) + 1n; for (;;) { a % b; }";
    bigint_divide_negatives_small_by_huge => "var a = -5n, b = -((1n << 1000000n) + 1n); for (;;) { a / b; }";
    bigint_divide_small_by_two_limbs => "var a = 3n, b = 1n << 40n; for (;;) { a / b; }";
    // Text that is not turned into limbs is still read: spaces, zeros, a prefix.
    bigint_parse_spaces => "var t = ' '.repeat(2040); for (;;) { BigInt(t); }";
    bigint_parse_many_spaces => "var t = [' '.repeat(65536), '1'].join(''); for (;;) { BigInt(t); }";
    bigint_parse_hex_zeros => "var t = ['0x', '0'.repeat(2040), '1'].join(''); for (;;) { BigInt(t); }";
    bigint_parse_zeros => "var t = ['0'.repeat(2040), '1'].join(''); for (;;) { BigInt(t); }";
    bigint_equals_zeros => "var t = ['0'.repeat(2040), '1'].join(''); for (;;) { 1n == t; }";
    bigint_parse_spaces_then_digit => "var t = [' '.repeat(2040), '1'].join(''); for (;;) { BigInt(t); }";
    bigint_less_than_spaces_then_digit => "var t = [' '.repeat(2040), '1'].join(''); for (;;) { 1n < t; }";
    bigint_parse_hex_prefix => "for (;;) { BigInt('0x1'); }";
    bigint_parse_binary_prefix => "for (;;) { BigInt('0b1'); }";
    bigint_parse_octal_prefix => "for (;;) { BigInt('0o7'); }";
    bigint_equals_hex_string => "for (;;) { 1n == '0x1'; }";
    // A power-of-two radix is charged its call like the decimal one.
    bigint_to_string_radix32_in_a_loop => "var a = 1n << 33n; for (;;) { a.toString(32); }";
    bigint_to_string_radix36_in_a_loop => "var a = 1n << 33n; for (;;) { a.toString(36); }";
    bigint_to_string_negative_hex_in_a_loop => "var a = -(1n << 33n); for (;;) { a.toString(16); }";
    // A text that expands to a few characters leaves most of its steps in the last window.
    string_normalize_nfkd_expanding => "for (;;) { '\\ufdfa'.normalize('NFKD'); }";
    string_normalize_nfkc_expanding => "for (;;) { '\\ufdfa'.normalize('NFKC'); }";
    // One mark inserted before a quarter of a million others: a single insertion of that many moves.
    string_normalize_long_insertion => "var s = 'a' + '\\u0301'.repeat(1 << 18) + '\\u0323'; for (;;) { s.normalize('NFD'); }";
    // A starter whose class lookup scans 24 blocks of the table: about 1,200 fuel a character.
    string_normalize_long_class_lookup => "var s = '\\u{1e02d}'.repeat(1 << 16); for (;;) { s.normalize('NFD'); }";
    // The same starter under NFC: each pair is also looked up in the composition table, a binary search of about 2,000 fuel.
    string_normalize_long_class_lookup_composed => "var s = '\\u{1e02d}'.repeat(1 << 14); for (;;) { s.normalize('NFC'); }";
    // A short text that composes leaves its steps in the last window unless they are handed over when it ends.
    string_normalize_short_text_in_a_loop => "var s = '\\u4e00'.repeat(10); for (;;) { s.normalize('NFC'); }";
    // A one-limb divisor takes the single-pass division: one call is about a million fuel.
    bigint_divide_one_limb => "var a = (1n << 1000000n) - 1n; for (;;) { a / 3n; }";
    bigint_pow => "var a = (1n << 300000n) - 1n; for (;;) { a ** 3n; }";
    // A power-of-two radix converts one digit at a time, 40 fuel each, up to a million of them.
    bigint_to_string_binary => "var a = (1n << 1000000n) - 1n; for (;;) { a.toString(2); }";
    bigint_parse_hex => "var t = '0x' + 'f'.repeat(250000); for (;;) { BigInt(t); }";
    // A string that is not equal to the BigInt is parsed to find out.
    bigint_equals_string => "var t = '9'.repeat(100000); for (;;) { 1n == t; }";
    bigint_less_than_string => "var t = '9'.repeat(100000); for (;;) { 1n < t; }";
    // A character that decomposes and recomposes: five lookups or more each, about 5k fuel a character.
    string_normalize_nfc_high => "var s = '\\u0100'.repeat(30000); for (;;) { s.normalize('NFC'); }";
    string_normalize_nfd_ascii => "var s = 'a'.repeat(100000); for (;;) { s.normalize('NFD'); }";
    // NFC's shortcut for latin1 text: no lookups, a few passes over the text.
    string_normalize_nfc_latin1 => "var s = 'a'.repeat(300000); for (;;) { s.normalize(); }";
    // One mark after a run of lower-class marks is compared with each of them.
    string_normalize_compose_scan => "var s = 'a' + '\\u0323'.repeat(100000) + '\\u0301'; for (;;) { s.normalize('NFC'); }";
    // localeCompare normalizes both strings the same way.
    string_locale_compare_marks => "var a = 'a' + '\\u0323\\u0301'.repeat(1 << 14), b = a + 'b'; for (;;) { a.localeCompare(b); }";
    // The final comparison of the two texts is one pass, about 30 fuel a character.
    string_locale_compare_very_long_latin1 => "var a = 'a'.repeat(900000), b = 'a'.repeat(900000); for (;;) { a.localeCompare(b); }";
    string_locale_compare_long_latin1 => "var a = 'a'.repeat(300000), b = 'a'.repeat(300000); for (;;) { a.localeCompare(b); }";
    // Controls: the interrupt handler already runs here, so these stay green.
    control_empty_loop => "for (;;) {}";
    control_arithmetic_loop => "var x = 0; for (;;) { x = (x * 31 + 7) | 0; }";
    control_regexp_backtracking => "for (;;) { /(a+)+$/.test('a'.repeat(40) + 'b'); }";
}

macro_rules! floor_cases {
    ($($name:ident => $body:expr;)*) => {$(
        fn $name() { hot_with_floor(stringify!($name), $body, D3_FLOOR); }
    )*};
}

macro_rules! floor_only_cases {
    ($($name:ident => $body:expr;)*) => {$(
        fn $name() { hot_checked(stringify!($name), $body, D3_FLOOR, false); }
    )*};
}

/// ADR-0182 D3's floor per tick (50 fuel per unit).
const D3_FLOOR: u64 = 500_000;

// A needle of 24 to 32 characters against a haystack of another width is charged by count (19.6 fuel a character, so a unit
// of work every 16 characters): a tick is 1.9M to 2.2M fuel. Left free, as an 8-bit comparison of that length is, a tick
// of the loop would run 8.5M, so a bound of 4M tells the two apart.
fn string_startswith_mixed_24_in_a_loop_is_charged() {
    hot_under(
        "string_startswith_mixed_24",
        "var a = 'a'.repeat(100) + '\\u0100', b = 'a'.repeat(24); for (;;) { a.startsWith(b); }",
        4_000_000,
    );
}

fn string_startswith_mixed_32_in_a_loop_is_charged() {
    hot_under(
        "string_startswith_mixed_32",
        "var a = 'a'.repeat(100) + '\\u0100', b = 'a'.repeat(32); for (;;) { a.startsWith(b); }",
        4_000_000,
    );
}

// Loops that call a patched builtin on a tiny input: a charge taken for work not yet done would show here as a tick
// that costs too little fuel.
floor_cases! {
    json_parse_small_in_a_loop => "for (;;) { JSON.parse('1'); }";
    join_small_in_a_loop => "for (;;) { [1].join(); }";
    sort_small_strings_in_a_loop => "for (;;) { ['b', 'a', 'c'].sort(); }";
    sort_of_100k_short_strings => "var w = []; for (var j = 0; j < 1000; j++) w.push('s' + j); var a = []; for (var i = 0; i < 100000; i++) { a.push(w[(i * 7919) % 1000]); } for (;;) { a.sort(); a.reverse(); }";
    // A double becomes its string on the first comparison it takes part in, about 4k fuel each.
    sort_of_100k_doubles => "var a = []; for (var i = 0; i < 100000; i++) { a.push(((i * 7919) % 100003) / 7 + 0.5); } for (;;) { a.sort(); a.reverse(); }";
    // The string of a double costs more the further its exponent is from 0: denormals, and very large and small values.
    sort_of_100k_denormal_doubles => "var a = []; for (var i = 0; i < 100000; i++) { a.push(((i * 7919) % 100003 + 1) * 1e-310); } for (;;) { a.sort(); a.reverse(); }";
    sort_of_100k_huge_doubles => "var a = []; for (var i = 0; i < 100000; i++) { a.push(((i * 7919) % 100003 + 1) * 1.23e290); } for (;;) { a.sort(); a.reverse(); }";
    sort_of_100k_tiny_doubles => "var a = []; for (var i = 0; i < 100000; i++) { a.push(((i * 7919) % 100003 + 1) * 1.23e-200); } for (;;) { a.sort(); a.reverse(); }";
    // Tiny inputs in a loop: a charge for work not done (a chunk, a needle's length) would show here.
    // A character the haystack cannot hold: the search answers at once, and a charge for the positions it did not scan would
    // show here as a tick that costs too little fuel.
    string_indexof_wide_char_in_ascii_in_a_loop => "var s = 'a'.repeat(1 << 20); for (;;) { s.indexOf('\\u0100'); }";
    string_includes_wide_char_in_ascii_in_a_loop => "var s = 'a'.repeat(1 << 20); for (;;) { s.includes('\\u20ac'); }";
    // The same in one window of positions, which the usual path answers without the general one.
    string_split_wide_char_in_short_ascii_in_a_loop => "var s = 'a'.repeat(30000); for (;;) { s.split('\\u0100'); }";
    string_split_wide_char_in_ascii_in_a_loop => "var s = 'a'.repeat(1 << 20); for (;;) { s.split('\\u0100'); }";
    string_replace_wide_char_in_ascii_in_a_loop => "var s = 'a'.repeat(1 << 20); for (;;) { s.replace('\\u0100b', 'x'); }";
    // Short BigInts: the work is a few limbs, and its charge must not exceed what it costs.
    bigint_multiply_tiny_in_a_loop => "for (;;) { 1n * 2n; }";
    bigint_divide_tiny_in_a_loop => "for (;;) { 7n / 3n; }";
    bigint_to_string_tiny_in_a_loop => "for (;;) { String(5n); }";
    bigint_parse_tiny_in_a_loop => "for (;;) { BigInt('9'); }";
    bigint_pow_tiny_in_a_loop => "for (;;) { 3n ** 40n; }";
    bigint_multiply_two_limbs_in_a_loop => "var a = 1n << 40n; for (;;) { a * a; }";
    bigint_to_string_binary_tiny_in_a_loop => "var a = 1n << 70n; for (;;) { a.toString(2); }";
    bigint_parse_hex_tiny_in_a_loop => "for (;;) { BigInt('0xffffffffffffffffff'); }";
    // A hex text of one chunk or a few: the parse is charged by its digits, not left to the up-front charge for the text.
    bigint_parse_hex_one_chunk_in_a_loop => "var t = '0x' + 'f'.repeat(2047); for (;;) { BigInt(t); }";
    bigint_parse_hex_512_in_a_loop => "var t = '0x' + 'f'.repeat(512); for (;;) { BigInt(t); }";
    bigint_parse_digits_in_a_loop => "for (;;) { BigInt('123456789012345678901234567890'); }";
    bigint_to_string_two_limbs_in_a_loop => "var a = 1n << 70n; for (;;) { a.toString(); }";
    // Tiny texts: a charge for work not done would show here as a tick that costs too little fuel.
    string_normalize_tiny_in_a_loop => "for (;;) { '\\u00e9'.normalize(); }";
    string_normalize_nfd_tiny_in_a_loop => "for (;;) { '\\u00e9'.normalize('NFD'); }";
    string_normalize_compose_tiny_in_a_loop => "for (;;) { 'e\\u0301'.normalize('NFC'); }";
    string_normalize_ascii_tiny_in_a_loop => "for (;;) { 'a'.normalize('NFD'); }";
    string_locale_compare_tiny_in_a_loop => "for (;;) { '\\u00e9'.localeCompare('e'); }";
    // Past the table a class lookup returns at once: the text must not be charged as if it scanned it.
    string_normalize_astral => "var s = '\\u{1f600}'.repeat(1 << 16); for (;;) { s.normalize('NFC'); }";
    string_indexof_tiny_in_a_loop => "for (;;) { 'ab'.indexOf('b'); }";
    string_includes_tiny_in_a_loop => "for (;;) { 'ab'.includes('b'); }";
    string_split_tiny_in_a_loop => "for (;;) { 'a,b'.split(','); }";
    string_replace_tiny_in_a_loop => "for (;;) { 'a,b'.replace(',', ';'); }";
    string_repeat_tiny_in_a_loop => "for (;;) { 'a'.repeat(2); }";
    string_repeat_two_chars_in_a_loop => "for (;;) { 'ab'.repeat(2); }";
    string_padstart_tiny_in_a_loop => "for (;;) { 'a'.padStart(3, 'xy'); }";
    string_padstart_one_char_tiny_in_a_loop => "for (;;) { 'a'.padStart(3); }";
    string_less_tiny_in_a_loop => "var a = 'ab', b = 'ac'; for (;;) { a < b; }";
    string_equals_tiny_in_a_loop => "var a = 'ab', b = 'ac'; for (;;) { a === b; }";
    typedarray_set_one_in_a_loop => "var u = new Uint8Array(4); for (;;) { u.set([1]); }";
}

// The default sort has no clock read of its own to lean on after its first pass: 100k elements of two kinds.
hot_cases! {
    // A comparator function: a bytecode one is polled by the call, a native one by nothing of its own.
    sort_with_function_comparator_in_a_loop => "var a = []; for (var i = 0; i < 100000; i++) { a.push((i * 7919) % 100003); } function c(p, q) { return p - q; } for (;;) { a.sort(c); a.reverse(); }";
    sort_with_native_comparator_in_a_loop => "var a = []; for (var i = 0; i < 100000; i++) { a.push((i * 7919) % 100003); } for (;;) { a.sort(Math.min); a.reverse(); }";
    // Its cheapest comparisons (a reversed run, 47 fuel each) tick at 497k fuel, a hair under the 500k D3 asks of tiny calls.
    sort_of_100k_numbers => "var a = []; for (var i = 0; i < 100000; i++) { a.push((i * 7919) % 100003); } for (;;) { a.sort(); a.reverse(); }";
    sort_write_back_in_a_loop => "var a = []; for (var i = 0; i < 200000; i++) a.push((i * 7919) % 200003); for (;;) { a.sort(); a.reverse(); }";
    // The pass that makes the ints' strings visits every element: one that is not an int is charged for the visit too.
    sort_of_200k_strings_with_no_ints => "var a = new Array(200000).fill('x'); for (;;) { a.sort(); }";
    fast_slice_in_a_loop => "var a = []; for (var i = 0; i < 100000; i++) a.push(i); for (;;) { a.slice(); }";
    sort_undefined_in_a_loop => "var a = []; for (var i = 0; i < 100000; i++) a.push(undefined); for (;;) { a.sort(); }";
    sort_trailing_delete_in_a_loop => "for (;;) { Array.prototype.sort.call({ length: 1000000, 0: 'a' }); }";
    // JSON.stringify's replacer list is deduplicated through includes, called from C with no poll of its own.
    json_stringify_replacer_keys_in_a_loop => "var o = {}, k = []; for (var i = 0; i < 2000; i++) { k.push('k' + i); } for (;;) { JSON.stringify(o, k); }";
    arraylike_splice_delete_in_a_loop => "for (;;) { Array.prototype.splice.call({ length: 1000000 }, 0, 1000000); }";
    join_long_strings_in_a_loop => "var s = 'x'.repeat(65536), a = []; for (var i = 0; i < 20; i++) a.push(s); for (;;) { a.join(''); }";
    join_wide_strings_in_a_loop => "var s = 'x'.repeat(65536), a = ['\\u0100' + s]; for (var i = 0; i < 19; i++) a.push(s); for (;;) { a.join(''); }";
    // About 294 KiB built by concatenation only (a rope): its conversion is one gap of about 8M fuel once the rope's length
    // is charged before it, and over 10M with the previous tick merged into it.
    json_parse_rope_in_a_loop => "var t = '1,'; for (var i = 0; i < 17; i++) t = t + t; t = '[' + t + '1,'.repeat(19456) + '1]'; for (;;) { JSON.parse(t); }";
    json_parse_long_strings_in_a_loop => "var x = 'x'.repeat(16384), p = []; for (var i = 0; i < 16; i++) p.push('\"' + x + '\"'); var t = '[' + p.join(',') + ']'; for (;;) { JSON.parse(t); }";
    // 33 values of 12 KiB: the 32-value trigger is not reached before the byte trigger; a gap is about 6.5M fuel with the
    // byte trigger and about 12M without it.
    json_parse_33_long_strings_in_a_loop => "var x = 'x'.repeat(12288), p = []; for (var i = 0; i < 33; i++) p.push('\"' + x + '\"'); var t = '[' + p.join(',') + ']'; for (;;) { JSON.parse(t); }";
    // Equal-length keys that share a 1000-character prefix: each includes compares them to the end, and compares add up
    // to hundreds of millions of fuel between two clock reads unless the comparison itself is charged.
    json_stringify_long_similar_keys_in_a_loop => "var p = 'p'.repeat(1000), k = []; for (var i = 0; i < 300; i++) { k.push(p + i); } for (;;) { JSON.stringify({}, k); }";
    // One comparison of two 1 MiB strings that differ in the last character, in a loop.
    // flat strings (join builds one) and ropes (concatenation builds one) compare through different code
    string_compare_long_in_a_loop => "var x = 'a'.repeat(1 << 20), a = [x, 'c'].join(''), b = [x, 'b'].join(''); for (;;) { a < b; }";
    string_equals_long_in_a_loop => "var x = 'a'.repeat(1 << 20), a = [x, 'c'].join(''), b = [x, 'b'].join(''); for (;;) { a === b; }";
    string_rope_compare_long_in_a_loop => "var x = 'a'.repeat(1 << 20), a = x + 'c', b = x + 'b'; for (;;) { a < b; }";
    string_rope_equals_long_in_a_loop => "var x = 'a'.repeat(1 << 20), a = x + 'c', b = x + 'b'; for (;;) { a === b; }";
    string_startswith_long_in_a_loop => "var a = 'a'.repeat(1 << 19) + 'b', b = 'a'.repeat(1 << 19) + 'c'; for (;;) { a.startsWith(b); }";
    // One position of at most JS_POLL_CMP_FAST characters is not charged (about 70 fuel at 32 characters of 8 bits, 431 at 22 of
    // mixed widths), so a loop of them is bounded by the interpreter's own polls.
    string_startswith_short_in_a_loop => "var a = 'a'.repeat(100), b = 'a'.repeat(32); for (;;) { a.startsWith(b); }";
    string_startswith_mixed_in_a_loop => "var a = 'a'.repeat(100) + '\\u0100', b = 'a'.repeat(22); for (;;) { a.startsWith(b); }";
    string_includes_quadratic => "('a'.repeat(1 << 22)).includes('a'.repeat((1 << 21) - 1) + 'b');";
    string_replace_quadratic => "('a'.repeat(1 << 22)).replace('a'.repeat((1 << 21) - 1) + 'b', 'x');";
    // 32k pieces: dropping the result frees every one, in a loop of its own that nothing polls, which at a million pieces
    // is a gap of 50M fuel by itself.
    string_split_many_pieces_in_a_loop => "var s = ','.repeat(1 << 15); for (;;) { s.split(','); }";
    // One call that scans a few thousand positions: the charge for what a call did must be there when it finds the needle,
    // when it does not, and when the scan is long enough to run in chunks.
    string_indexof_short_needle_in_a_loop => "var s = 'a'.repeat(1 << 23); for (;;) { s.indexOf('ab'); }";
    string_lastindexof_short_needle_in_a_loop => "var s = 'a'.repeat(1 << 23); for (;;) { s.lastIndexOf('ab'); }";
    string_indexof_found_in_a_loop => "var s = 'a'.repeat(100) + 'b'; for (;;) { s.indexOf('ab'); }";
    string_indexof_absent_in_a_loop => "var s = 'a'.repeat(100); for (;;) { s.indexOf('ab'); }";
    string_indexof_char_found_in_a_loop => "var s = 'a'.repeat(30000) + 'b'; for (;;) { s.indexOf('b'); }";
    string_indexof_char_absent_in_a_loop => "var s = 'a'.repeat(30000); for (;;) { s.indexOf('b'); }";
    string_lastindexof_char_found_in_a_loop => "var s = 'b' + 'a'.repeat(30000); for (;;) { s.lastIndexOf('b'); }";
    string_lastindexof_char_absent_in_a_loop => "var s = 'a'.repeat(30000); for (;;) { s.lastIndexOf('b'); }";
    // The separator is not in a string of one window of positions, and is a few windows away in the other.
    string_split_absent_in_a_loop => "var s = 'a'.repeat(30000); for (;;) { s.split('b'); }";
    // One position over a window: the first window is scanned, and the few positions after it are all that is left.
    string_split_over_a_window_in_a_loop => "var s = 'a'.repeat(32778); for (;;) { s.split('b'); }";
    string_split_far_in_a_loop => "var s = 'a'.repeat(100000) + ','; for (;;) { s.split(','); }";
    string_split_no_match_in_a_loop => "var s = 'a'.repeat(1 << 20); for (;;) { s.split('b'); }";
    string_replaceall_many_in_a_loop => "var s = ','.repeat(1 << 15); for (;;) { s.replaceAll(',', ';'); }";
    // An array of one long string, searched for another of the same length that differs at the end: each element costs a
    // comparison of the whole string, so a chunk of elements must be sized by the needle.
    array_includes_long_strings_in_a_loop => "var s = 'a'.repeat(4096), a = Array(4096).fill(s), t = 'a'.repeat(4095) + 'b'; for (;;) { a.includes(t); }";
    array_indexof_long_strings_in_a_loop => "var s = 'a'.repeat(4096), a = Array(4096).fill(s), t = 'a'.repeat(4095) + 'b'; for (;;) { a.indexOf(t); }";
    array_lastindexof_long_strings_in_a_loop => "var s = 'a'.repeat(4096), a = Array(4096).fill(s), t = 'a'.repeat(4095) + 'b'; for (;;) { a.lastIndexOf(t); }";
    // A needle of 32 characters that matches its first 31 everywhere: every position compares them, in each width.
    string_split_dense_in_a_loop => "var s = 'a'.repeat(1 << 20), n = 'a'.repeat(31) + 'b'; for (;;) { s.split(n); }";
    string_split_dense_wide_in_a_loop => "var s = '\\u0100'.padStart((1 << 20) + 1, 'a'), n = 'a'.repeat(31) + '\\u0101'; for (;;) { s.split(n); }";
    string_replace_dense_in_a_loop => "var s = 'a'.repeat(1 << 20), n = 'a'.repeat(31) + 'b'; for (;;) { s.replace(n, 'x'); }";
    string_replace_dense_wide_in_a_loop => "var s = '\\u0100'.padStart((1 << 20) + 1, 'a'), n = 'a'.repeat(31) + '\\u0101'; for (;;) { s.replace(n, 'x'); }";
    string_indexof_dense_in_a_loop => "var s = 'a'.repeat(1 << 20), n = 'a'.repeat(31) + 'b'; for (;;) { s.indexOf(n); }";
    string_indexof_dense_wide_in_a_loop => "var s = '\\u0100'.padStart((1 << 20) + 1, 'a'), n = 'a'.repeat(31) + '\\u0101'; for (;;) { s.indexOf(n); }";
    string_indexof_dense_narrow_in_wide_in_a_loop => "var s = '\\u0100'.padStart((1 << 20) + 1, 'a'), n = 'a'.repeat(31) + 'b'; for (;;) { s.indexOf(n); }";
    string_indexof_dense_wide_in_narrow_in_a_loop => "var s = 'a'.repeat(1 << 20), n = 'a'.repeat(31) + '\\u0101'; for (;;) { s.indexOf(n); }";
    string_lastindexof_dense_wide_in_a_loop => "var s = '\\u0100'.padEnd((1 << 20) + 1, 'a'), n = '\\u0101' + 'a'.repeat(31); for (;;) { s.lastIndexOf(n); }";
    // The empty pattern matches at every position: a piece, or a copy, each.
    string_split_empty_in_a_loop => "var s = 'a'.repeat(1 << 15); for (;;) { s.split(''); }";
    string_replaceall_empty_in_a_loop => "var s = 'a'.repeat(1 << 15); for (;;) { s.replaceAll('', '-'); }";
    // Two strings of one length and different widths, compared to the end.
    string_compare_mixed_in_a_loop => "var x = 'a'.repeat(1 << 16), a = [x, 'b'].join(''), b = [x, '\\u0100'].join(''); for (;;) { a < b; }";
    string_equals_mixed_in_a_loop => "var x = 'a'.repeat(1 << 16), a = [x, 'b'].join(''), b = [x, '\\u0100'].join(''); for (;;) { a === b; }";
    array_includes_mixed_strings_in_a_loop => "var s = 'a'.repeat(4096), a = Array(4096).fill(s), t = 'a'.repeat(4095) + '\\u0100'; for (;;) { a.includes(t); }";
    // The buffer of a pad is as wide as its result from the start: a wide `this` must not widen it after the fill.
    string_padstart_wide_in_a_loop => "for (;;) { '\\u0100'.padStart(1 << 20); }";
    // A call of a pad with a long filler that fills in two copies: the call itself is charged.
    string_padstart_long_filler_in_a_loop => "var f = 'ab'.repeat(40); for (;;) { 'abcdefgh'.padStart(9, f); }";
    // The copy of `this` into the result is charged as a copy: long, wide, and into a buffer the filler made wide.
    string_padend_long_this_in_a_loop => "var s = 'a'.repeat(1 << 16); for (;;) { s.padEnd(s.length + 1); }";
    string_padstart_long_this_in_a_loop => "var s = 'a'.repeat(1 << 16); for (;;) { s.padStart(s.length + 1); }";
    string_padend_wide_this_in_a_loop => "var s = '\\u0100'.repeat(1 << 12); for (;;) { s.padEnd(s.length + 1); }";
    string_padend_long_wide_this_in_a_loop => "var s = '\\u0100'.repeat(1 << 16); for (;;) { s.padEnd(s.length + 1); }";
    string_padstart_long_wide_this_in_a_loop => "var s = '\\u0100'.repeat(1 << 16); for (;;) { s.padStart(s.length + 1); }";
    string_padend_wide_filler_in_a_loop => "var s = 'a'.repeat(1 << 16); for (;;) { s.padEnd(s.length + 1, '\\u0100'); }";
    string_padstart_wide_filler_in_a_loop => "var s = 'a'.repeat(1 << 16); for (;;) { s.padStart(s.length + 1, '\\u0100'); }";
    // Copies into a wide buffer cost far more per character than into an 8-bit one.
    string_padstart_long_filler_into_wide_in_a_loop => "var f = 'ab'.repeat(5000); for (;;) { '\\u0100'.padStart(1 << 20, f); }";
    string_padend_long_filler_into_wide_in_a_loop => "var f = 'ab'.repeat(5000); for (;;) { '\\u0100'.padEnd(1 << 20, f); }";
    string_padstart_short_filler_into_wide_in_a_loop => "var f = 'ab'.repeat(32); for (;;) { '\\u0100'.padStart(1 << 20, f); }";
    string_padstart_wide_filler_of_pairs_in_a_loop => "var f = '\\u0100b'.repeat(5000); for (;;) { 'a'.padStart(1 << 20, f); }";
    string_repeat_wide_in_a_loop => "var p = '\\u0100'.padEnd(10000, 'b'); for (;;) { p.repeat(100); }";
    // The call itself is charged in a fill chunk, however short.
    string_padstart_three_in_a_loop => "for (;;) { 'a'.padStart(3, 'x'); }";
    string_padstart_of_a_number_in_a_loop => "for (;;) { String.prototype.padStart.call(12345, 6); }";
    // A failed candidate after a long scan charges the scan; a miss in a short string charges the call.
    string_split_failed_candidate_in_a_loop => "var s = 'a'.repeat(30000) + 'bx'; for (;;) { s.split('by'); }";
    string_split_short_miss_in_a_loop => "for (;;) { 'ab'.split('ac'); }";
    // One long copy is charged and polled a piece at a time: of `this`, of the filler's remainder, of each full copy.
    string_padend_long_this_into_wide_in_a_loop => "var s = 'a'.repeat(1 << 20); for (;;) { s.padEnd(s.length + 1, '\\u0100'); }";
    string_padstart_long_this_into_wide_in_a_loop => "var s = 'a'.repeat(1 << 20); for (;;) { s.padStart(s.length + 1, '\\u0100'); }";
    string_padend_huge_this_into_wide_in_a_loop => "var s = 'a'.repeat(1 << 22); for (;;) { s.padEnd(s.length + 1, '\\u0100'); }";
    string_padend_1m_wide_this_in_a_loop => "var s = '\\u0100'.repeat(1 << 20); for (;;) { s.padEnd(s.length + 1); }";
    string_padstart_long_filler_copies_in_a_loop => "var f = 'ab'.repeat(1 << 19); for (;;) { '\\u0100'.padStart(1 << 21, f); }";
    string_padstart_long_filler_remainder_in_a_loop => "var f = 'ab'.repeat(1 << 19); for (;;) { '\\u0100'.padStart(1 << 20, f); }";
    string_repeat_long_wide_in_a_loop => "var p = '\\u0100'.padEnd(1 << 20, 'b'); for (;;) { p.repeat(3); }";
    string_padstart_filler_remainder_into_wide_in_a_loop => "var f = 'ab'.repeat(4096); for (;;) { '\\u0100'.padStart(8192, f); }";
    // A candidate that fails at the last position still charges the call.
    string_split_miss_at_the_end_in_a_loop => "for (;;) { 'aab'.split('ac'); }";
    string_padstart_in_a_loop => "for (;;) { 'x'.padStart(1000000, 'ab').length; }";
    string_repeat_one_char_in_a_loop => "for (;;) { 'x'.repeat(1 << 20).length; }";
    json_parse_long_keys_in_a_loop => "var x = 'x'.repeat(4096), p = []; for (var i = 0; i < 64; i++) p.push('\"k' + i + x + '\":1'); var t = '{' + p.join(',') + '}'; for (;;) { JSON.parse(t); }";
}

macro_rules! deadline_cases {
    ($($name:ident => $body:expr;)*) => {$(
        fn $name() { deadline(stringify!($name), $body); }
    )*};
}

deadline_cases! {
    deadline_ends_string_indexof_quadratic => concat!(big!(22), ".indexOf(", big!(21), " + 'b');");
    deadline_ends_bigint_multiply => "var a = (1n << 480000n) - 1n; for (;;) { a * a; }";
    deadline_ends_bigint_pow => "var a = (1n << 300000n) - 1n; for (;;) { a ** 3n; }";
    deadline_ends_bigint_to_string_binary => "var a = (1n << 1000000n) - 1n; for (;;) { a.toString(2); }";
    deadline_ends_string_normalize => r"('a' + '̣́'.repeat(1 << 16)).normalize('NFD');";
    deadline_ends_string_locale_compare => "var a = 'a' + '\\u0323\\u0301'.repeat(1 << 14); for (;;) { a.localeCompare(a + 'b'); }";
    deadline_ends_arraylike_copywithin => "Array.prototype.copyWithin.call({ length: 2 ** 53 - 1 }, 0, 1);";
}

// Builtins whose single call walks an unbounded or heap-sized stretch with no poll: a sparse array-like of length 2**53-1
// that concat and flat visit one index at a time, and a rope that a Map or Set key walks without flattening.
hot_cases! {
    arraylike_concat => "[].concat({ length: 2 ** 53 - 1, [Symbol.isConcatSpreadable]: true });";
    arraylike_flat => "Array.prototype.flat.call({ length: 2 ** 53 - 1 });";
    // 22 doublings: a rope of 8 Mi characters, hashed leaf by leaf without being flattened.
    map_has_rope_key_in_a_loop => "var r = 'ab'; for (var i = 0; i < 22; i++) r = r + r; var m = new Map(); for (;;) { m.has(r); }";
    set_add_rope_key_in_a_loop => "var r = 'ab'; for (var i = 0; i < 22; i++) r = r + r; for (;;) { new Set().add(r); }";
    // A Map key is hashed on every call; one flat key of 16 Mi characters is a single stretch.
    map_has_flat_long_key_in_a_loop => "var k = 'x'.repeat(1 << 24), m = new Map(); for (;;) { m.has(k); }";
    // The add and set path hashes its key once, then finds or adds it: it must be charged too.
    set_add_flat_long_key_in_a_loop => "var k = 'x'.repeat(1 << 24), st = new Set(); for (;;) { st.add(k); }";
    map_set_flat_long_key_in_a_loop => "var k = 'x'.repeat(1 << 24), m = new Map(); for (;;) { m.set(k, 1); }";
    // A string is atomised once, so the loop makes a fresh key each time.
    property_lookup_fresh_long_keys_in_a_loop => "var o = {}; for (;;) { o['x'.repeat(1 << 20)]; }";
    // Keys under the 2,048-character chunk are hashed in one stretch and charged after it.
    map_has_key_under_the_chunk_in_a_loop => "var k = 'x'.repeat(2047), m = new Map(); for (;;) { m.has(k); }";
    map_has_rope_under_the_chunk_in_a_loop => "var r = 'x'.repeat(1023) + 'y'.repeat(1024), m = new Map(); for (;;) { m.has(r); }";
    // A rope of one-character leaves (914 characters, 402 leaves): 'a' + 513 'x' stays a rope, and each round adds
    // a leaf at either end (appending at one end merges into the last leaf). The leaves, not the characters, are what
    // its hash costs. More rounds cost the build itself a stretch over the bound: it is quadratic.
    map_has_many_leaf_rope_under_the_chunk_in_a_loop => "var t = 'a' + 'x'.repeat(513); for (var i = 0; i < 200; i++) { t = t + 'b'; t = 'c' + t; } var m = new Map(); for (;;) { m.has(t); }";
    // The same, doubled past 1 MiB (the leaves are shared, so the build stays cheap): the long path walks about 800K leaves.
    map_has_many_leaf_long_rope_in_a_loop => "var t = 'a' + 'x'.repeat(513); for (var i = 0; i < 200; i++) { t = t + 'b'; t = 'c' + t; } for (var j = 0; j < 11; j++) t = t + t; var m = new Map(); for (;;) { m.has(t); }";
    property_lookup_fresh_keys_under_the_chunk_in_a_loop => "var o = {}, n = 0; for (;;) { o['x'.repeat(2040) + n++]; }";
}

deadline_cases! {
    deadline_ends_arraylike_concat => "[].concat({ length: 2 ** 53 - 1, [Symbol.isConcatSpreadable]: true });";
    deadline_ends_arraylike_flat => "Array.prototype.flat.call({ length: 2 ** 53 - 1 });";
    // 28 doublings: 2**29 characters, hashed in one call with no memory beyond the 28 rope nodes.
    deadline_ends_map_has_rope_key => "var r = 'ab'; for (var i = 0; i < 28; i++) r = r + r; new Map().has(r);";
    deadline_ends_set_add_rope_key => "var r = 'ab'; for (var i = 0; i < 28; i++) r = r + r; new Set().add(r);";
}

/// The names of every group in a pattern are collected by one scan, so a pattern of n forward `\k<name>` references
/// compiles in time linear in n and there is no runaway to cut off: the cell holds the cost linear (two scans per
/// reference would be quadratic, 16,000 of them about 46G fuel in one stretch).
fn regexp_forward_named_back_references_compile_in_linear_time() {
    let Some(sh) = shared() else { return };
    let used = |n: u32| {
        let r = run(
            sh,
            &format!(
                r#"function invoke(i){{ var p = '\\k<a>'.repeat({n}) + '(?<a>x)'; new RegExp(p); return 'done'; }}"#
            ),
            None,
        );
        assert!(builder_ok(&r), "the pattern of {n} forward references did not compile: {}", r.answer);
        r.fuel_used
    };
    let (f1, f4, f16) = (used(1000), used(4000), used(16000));
    // Linear: 15,000 more references cost five times what 3,000 more do; quadratic: seventeen times.
    assert!(
        (f16 - f1) <= 7 * (f4 - f1),
        "compiling 16,000 forward references cost {f16} fuel, 4,000 cost {f4}, 1,000 cost {f1}: not linear"
    );
    assert!(f16 - f1 <= 30_000_000, "compiling 16,000 forward references took {} fuel past 1,000", f16 - f1);
}

/// Building the runner's interrupt error must not run script. A hook that shrinks the array or
/// detaches the buffer a builtin is walking would otherwise run in the middle of it, so the callbacks
/// (each logs `cb`) must never run and the call must answer `cpu-budget`.
const HOOKS: [(&str, &str); 2] = [
    ("prepareStackTrace", "Error.prepareStackTrace = function(){ log('cb'); shrink(); return ''; };"),
    ("stackTraceLimit", "Error.stackTraceLimit = { valueOf(){ log('cb'); shrink(); return 5; } };"),
];

fn reentrancy(name: &str, victim: &str, shrink: &str, call: &str, ticks: u32) {
    let Some(sh) = shared() else { return };
    for (hook_name, hook) in HOOKS {
        let script = format!(
            "var v = {victim}; function shrink(){{ {shrink}; }} {hook} function invoke(i){{ {call}; return 'done'; }}"
        );
        let r = run_with_ticks(sh, &script, None, Some(ticks));
        assert!(
            r.answer.contains("cpu-budget"),
            "{name} ({hook_name}): a {ticks}-tick cap must end the builtin with cpu-budget, got: {}",
            r.answer
        );
        assert_eq!(r.callbacks, 0, "{name} ({hook_name}): the interrupt error ran script");
    }
}

/// A dense array of 2**bits `undefined`s: 512 of them, built by doubling, pushed again and again through `apply`, whose
/// argument list is charged at about 3 units for 32 elements. That is 6 ticks for 2**19, over `CAP`'s 3, so these
/// victims run under `DENSE_TICKS`; `concat`, `fill` and `Array.from` over a long array charge far more.
macro_rules! dense {
    ($bits:literal) => {
        concat!("(function () { var c = [undefined], a = []; while (c.length < 512) c = c.concat(c); while (a.length < (1 << ", $bits, ")) a.push.apply(a, c); return a; })()")
    };
}

/// The interrupt-tick cap of the cells over a long fast array: the builder takes about 6, and the builtin must take the call past 8.
const DENSE_TICKS: u32 = 8;

macro_rules! reentrancy_cases {
    ($($name:ident => $victim:expr, $shrink:expr, $call:expr;)*) => {$(
        fn $name() { reentrancy(stringify!($name), $victim, $shrink, $call, 3); }
    )*};
}

/// `reentrancy_cases!` with the tick cap of each row.
macro_rules! reentrancy_cases_at {
    ($($name:ident => $victim:expr, $shrink:expr, $call:expr, $ticks:expr;)*) => {$(
        fn $name() { reentrancy(stringify!($name), $victim, $shrink, $call, $ticks); }
    )*};
}

reentrancy_cases_at! {
    reentrancy_copywithin => dense!("19"), "v.length = 0", "v.copyWithin(0, 1)", DENSE_TICKS;
    reentrancy_reverse => dense!("19"), "v.length = 0", "v.reverse()", DENSE_TICKS;
    reentrancy_sort => "Array(1 << 13).fill(1)", "v.length = 0", "v.sort()", 3;
    reentrancy_indexof => dense!("19"), "v.length = 0", "v.indexOf(2)", DENSE_TICKS;
    reentrancy_typedarray_set => "new Uint8Array(1 << 19)", "v.buffer.transfer()", concat!("v.set(", dense!("19"), ")"), DENSE_TICKS;
}

/// The victim builders of the abort and reentrancy cells must themselves finish under the cap their cell runs under, or a
/// cell would end in its builder and pass without reaching the builtin it is about. The long arrays are built by
/// `apply` (the cheapest charge of the ways to build one), and their elements are `undefined`: reverse,
/// copyWithin, slice and splice cost the same fuel per element over them as over numbers, indexOf, lastIndexOf and
/// includes 15 to 35 percent less. The join and sort cells need values, so they use a shorter filled array that
/// their builtin still runs past the cap on.
/// The run returned a value (`Ok`), not an error or a trap.
fn builder_ok(r: &Run) -> bool {
    matches!(&r.outcome, Outcome::Other(s) if s.starts_with("returned Result(Ok(")) && !r.answer.contains("cpu-budget")
}

fn the_victim_builders_finish_under_the_tick_cap() {
    let Some(sh) = shared() else { return };
    for (bits, build) in [(18, dense!("18")), (19, dense!("19"))] {
        let r = run_with_ticks(
            sh,
            &format!("var v = {build}; function invoke(i){{ return 'done'; }}"),
            None,
            Some(DENSE_TICKS),
        );
        assert!(builder_ok(&r), "the 2**{bits} builder does not finish under the {DENSE_TICKS}-tick cap: {}", r.answer);
    }
    // The victims of the join and sort cells hold values, which cost fuel to fill in: the longest that finishes.
    let r = run_with_ticks(sh, "var v = Array(1 << 13).fill(1); function invoke(i){ return 'done'; }", None, Some(3));
    assert!(builder_ok(&r), "the filled victim does not finish under the 3-tick cap: {}", r.answer);
    let r = run_with_ticks(sh, "var v = new Uint8Array(1 << 19); function invoke(i){ return 'done'; }", None, Some(3));
    assert!(builder_ok(&r), "the typed-array victim does not finish under the 3-tick cap: {}", r.answer);
    // The string victims: a haystack, its needle, and the 1 MiB strings of the comparison cells.
    for (name, build) in [("2**22 string", big!(22)), ("2**21 string", big!(21)), ("2**20 string", big!(20))] {
        let r = run_with_ticks(sh, &format!("var v = {build}; function invoke(i){{ return 'done'; }}"), None, Some(3));
        assert!(builder_ok(&r), "the {name} builder does not finish under the 3-tick cap: {}", r.answer);
    }
}

/// The victims of the reviver reentrancy cells parse under the cap on their own, so those cells end in the walk.
fn the_reviver_victims_parse_under_the_tick_cap() {
    let Some(sh) = shared() else { return };
    for (name, victim) in [
        ("array text", r#"'[' + '1,'.repeat(1499) + '1]'"#),
        (
            "object text",
            r#"(function () { var p = []; for (var i = 0; i < 1000; i++) p.push('"k' + i + '":1'); return '{' + p.join(',') + '}'; })()"#,
        ),
    ] {
        let r = run_with_ticks(
            sh,
            &format!("var v = {victim}; function invoke(i){{ JSON.parse(v); return 'done'; }}"),
            None,
            Some(3),
        );
        assert!(builder_ok(&r), "the {name} does not parse under the 3-tick cap: {}", r.answer);
    }
}

/// A list the cap stops while it is built never reaches its callee: 65,535 holes cost 4 ticks of reads, so a 3-tick cap
/// ends the call inside the list, and the callee (which logs `cb` when it runs) is not called.
fn a_stopped_argument_list_never_calls_the_callee() {
    let Some(sh) = shared() else { return };
    for call in ["f.apply(null, h)", "Reflect.apply(f, null, h)", "Reflect.construct(f, h)"] {
        let script = format!(
            "function f() {{ log('cb'); }} var h = new Array(65535); function invoke(i){{ {call}; return 'done'; }}"
        );
        let r = run_with_ticks(sh, &script, None, Some(3));
        assert!(
            r.answer.contains("cpu-budget"),
            "{call}: a 3-tick cap must end the list with cpu-budget, got: {}",
            r.answer
        );
        assert_eq!(r.callbacks, 0, "{call}: the callee ran on a list that was stopped");
    }
}

/// The same, with no builtin in play: an interpreted loop that trips under a 3-tick cap builds the
/// interrupt error in its own frame, and that must run no hook either.
fn reentrancy_interpreted_loop() {
    let Some(sh) = shared() else { return };
    for (hook_name, hook) in HOOKS {
        for (form, body) in [("bare", "for (;;) {}"), ("caught", "try { for (;;) {} } catch (e) { return 'caught'; }")]
        {
            let script = format!("function shrink(){{}} {hook} function invoke(i){{ {body} }}");
            let r = run_with_ticks(sh, &script, None, Some(3));
            assert!(
                r.answer.contains("cpu-budget"),
                "{hook_name} {form}: a 3-tick cap must end the loop with cpu-budget, got: {}",
                r.answer
            );
            assert_eq!(r.callbacks, 0, "{hook_name} {form}: the interrupt error ran script");
        }
    }
}

/// A builtin that is cut off answers an exception to its caller, which must not keep running: comparing a BigInt with a
/// string converts the string, and an exception out of that conversion was read as "not equal". The statement
/// after the comparison logs `cb`, and a script that went on would have logged it.
fn a_cut_off_conversion_in_a_comparison_stops_the_script() {
    let Some(sh) = shared() else { return };
    let digits = "(function () { var s = '9'; while (s.length < 300000) s = s + s; return s.slice(0, 300000); })()";
    for op in ["==", "<", "!=", ">="] {
        for (side, expr) in [("string last", format!("1n {op} t")), ("string first", format!("t {op} 1n"))] {
            let script = format!("var t = {digits}; function invoke(i){{ {expr}; log('cb'); return 'done'; }}");
            let r = run_with_ticks(sh, &script, None, Some(3));
            assert!(r.answer.contains("cpu-budget"), "{expr} ({side}): must end with cpu-budget, got: {}", r.answer);
            assert_eq!(r.callbacks, 0, "{expr} ({side}): the script went on after the cut-off conversion");
        }
    }
}

/// The interrupt is raised by a native frame (regexp backtracking), where the error is built inside
/// the builtin rather than at a bytecode exception label.
fn reentrancy_native_trip() {
    let Some(sh) = shared() else { return };
    for (hook_name, hook) in HOOKS {
        for (form, body) in [
            ("bare", "/(a+)+b/.test('a'.repeat(40));"),
            ("caught", "try { /(a+)+b/.test('a'.repeat(40)); } catch (e) { return 'caught'; }"),
        ] {
            let script = format!("function shrink(){{}} {hook} function invoke(i){{ {body} }}");
            let r = run_with_ticks(sh, &script, None, Some(3));
            assert!(
                r.answer.contains("cpu-budget"),
                "{hook_name} {form}: a 3-tick cap must end the match with cpu-budget, got: {}",
                r.answer
            );
            assert_eq!(r.callbacks, 0, "{hook_name} {form}: the interrupt error ran script");
        }
    }
}

/// A native iterator close must not call `return` (or read its getter) while an interrupt is pending.
fn iterator_close_runs_no_return_for_an_interrupt() {
    let Some(sh) = shared() else { return };
    let method = "return() { log('cb'); return {}; }";
    let getter = "get return() { log('cb'); return undefined; }";
    for (kind, ret) in [("method", method), ("getter", getter)] {
        for (call_name, call) in [
            ("Array.from", "Array.from(it, function(x){ for (;;) {} });"),
            ("new Map", "Map.prototype.set = function(){ for (;;) {} }; new Map(it);"),
        ] {
            let script = format!(
                "var it = {{ [Symbol.iterator]() {{ return {{ next() {{ return {{ value: [1, 2], done: false }}; }}, {ret} }}; }} }}; \
                 function invoke(i){{ {call} }}"
            );
            let r = run_with_ticks(sh, &script, None, Some(3));
            assert!(r.answer.contains("cpu-budget"), "{call_name} {kind}: expected cpu-budget, got: {}", r.answer);
            assert_eq!(r.callbacks, 0, "{call_name} {kind}: the iterator close ran script");
        }
    }
}

/// Control: the same `return` does run when the callback throws an ordinary error.
fn iterator_close_runs_return_for_an_ordinary_error() {
    let Some(sh) = shared() else { return };
    let script = "var it = { [Symbol.iterator]() { return { next() { return { value: [1, 2], done: false }; }, \
                  return() { log('cb'); return {}; } }; } }; \
                  function invoke(i){ try { Array.from(it, function(x){ throw 1; }); } catch (e) {} return 'done'; }";
    let r = run_with_ticks(sh, script, None, Some(3));
    assert!(r.callbacks >= 1, "return() never ran for an ordinary error ({})", r.answer);
}

/// The intercept is live: the same hooks do run when an ordinary error is built, so a zero count in
/// the cells above means the interrupt error ran no script, not that the hooks never fire.
fn the_reentrancy_hooks_fire_for_an_ordinary_error() {
    let Some(sh) = shared() else { return };
    for (hook_name, hook) in HOOKS {
        let script = format!(
            "function shrink(){{}} {hook} function invoke(i){{ try {{ null.x; }} catch (e) {{}} return 'done'; }}"
        );
        let r = run_with_ticks(sh, &script, None, Some(3));
        assert!(r.callbacks >= 1, "{hook_name}: the hook never ran for an ordinary error ({})", r.answer);
    }
}

/// The cap reaches the runner: a plain loop under the same environment ends with `cpu-budget`, so the
/// reentrancy cells' answer reflects the builtin, not a cap that was never applied.
fn the_tick_cap_environment_reaches_the_runner() {
    let Some(sh) = shared() else { return };
    let r = run_with_ticks(sh, "function invoke(i){ for (;;) {} }", None, Some(3));
    assert!(r.answer.contains("cpu-budget"), "a 3-tick cap must end an empty loop with cpu-budget, got: {}", r.answer);
}

// Builtins the sweep found beyond the named ones (ADR-0182 D3): a native loop with no poll of its own, one call or a loop of
// calls. A one-call body runs until the fuel safety net through `for (;;)` so a call that returns cannot end the run early.
hot_cases! {
    // A virtual iterator (an array iterator over an array-like of 2**53-1 items) walked by a native consumer.
    iterator_includes_arraylike => "var it = Array.prototype.keys.call({ length: 2 ** 53 - 1 }); for (;;) { it.includes(-1); }";
    iterator_drop_arraylike => "for (;;) { Array.prototype.keys.call({ length: 2 ** 53 - 1 }).drop(2 ** 53 - 2).next(); }";
    iterator_join_arraylike => "for (;;) { Array.prototype.values.call({ length: 2 ** 53 - 1 }).join(''); }";
    iterator_sum_precise_arraylike => "for (;;) { Math.sumPrecise(Array.prototype.keys.call({ length: 2 ** 53 - 1 })); }";
    set_is_disjoint_from_arraylike_keys => "var o = { size: 0, has() {}, keys: () => Array.prototype.values.call({ length: 2 ** 53 - 1 }) }; for (;;) { new Set([1]).isDisjointFrom(o); }";
    set_union_arraylike_keys => "var o = { size: 0, has() {}, keys: () => Array.prototype.values.call({ length: 2 ** 53 - 1 }) }; for (;;) { new Set([1]).union(o); }";
    // libregexp: the delete fast path (an empty replacement) restarts its private step budget at each match.
    regexp_replace_delete_fast_path => "var s = 'a'.repeat(20000); for (;;) { s.replace(/a(?:a{0,4000}b)?/g, ''); }";
    regexp_split_collect_loop => "var s = 'a'.repeat(20000); for (;;) { s.split(/a{0,4000}b/); }";
    regexp_replace_collect_loop => "var s = 'a'.repeat(20000); for (;;) { s.replace(/a(?:a{0,4000}b)?/g, 'x'); }";
    regexp_match_collect_loop => "var s = 'a'.repeat(20000); for (;;) { s.match(/a(?:a{0,4000}b)?/g); }";
    regexp_back_reference => "var s = 'a'.repeat(300000); for (;;) { /(a*)\\1b/.test(s); }";
    regexp_named_back_reference => "var s = 'a'.repeat(300000); for (;;) { /(?<x>a*)\\k<x>b/.test(s); }";
    // GetSubstitution: each unterminated `$<` scans to the end of the replacement; each match expands the replacement.
    substitution_unterminated_named_group => "var r = '$<'.repeat(200000); for (;;) { 'x'.replace(/(?<a>x)/, r); }";
    substitution_per_match_output => "var s = 'a'.repeat(3000), r = '$1'.repeat(200000); for (;;) { s.replace(/a(b)?/g, r); }";
    // Not pinned by a cell: the debit of a `$`-less stretch (it sits at the ceiling by the constants' figures, so no cell
    // separates it), and the chunk poll of a copy that widens (the heap leaves under 10M fuel of one).
    // A pattern with no `$` for millions of characters, and `$<` with a `>` far off or none: scans, charged by what they read.
    substitution_no_dollar_long => "var r = 'y'.repeat(1 << 21); for (;;) { 'x'.replace(/x/, r); }";
    substitution_unterminated_named_group_long_scan => "var r = '$<' + 'a'.repeat(1 << 21); for (;;) { 'x'.replace(/(?<a>x)/, r); }";
    substitution_unterminated_named_group_scan_in_a_loop => "var r = '$<' + 'a'.repeat(100000); for (;;) { 'x'.replace(/(?<a>x)/, r); }";
    substitution_unterminated_named_group_short_pattern => "var r = '$<'.repeat(60000); for (;;) { 'x'.replace(/(?<a>x)/, r); }";
    // Tokens far apart, and tokens that cost more than the rest: the pattern read and the name lookups are charged.
    substitution_text_in_a_loop => "var r = 'y'.repeat(100000); for (;;) { 'x'.replace(/x/, r); }";
    substitution_text_before_a_token_in_a_loop => "var r = 'y'.repeat(3000) + '$$'; for (;;) { 'x'.replace(/x/, r); }";
    substitution_sparse_tokens => "var r = ('y'.repeat(300) + '$1').repeat(400); for (;;) { 'x'.replace(/(x)/, r); }";
    substitution_sparse_tokens_long_pattern => "var r = ('y'.repeat(5000) + '$1').repeat(60); for (;;) { 'x'.replace(/(x)/, r); }";
    substitution_named_group_dense => "var r = '$<a>'.repeat(50000); for (;;) { 'x'.replace(/(?<a>x)/, r); }";
    // Fewer than 32 tokens and a long copy: the end of the call is the only poll of the expansion.
    substitution_long_copy_short_pattern => "var s = 'a'.repeat(1 << 16); for (;;) { s.replace(/a/, \"$'$'\"); }";
    // JSON.stringify's replacer list: the array builder, and the per-object walk of the list.
    json_stringify_sparse_replacer_array => "var r = new Array(300000000); for (;;) { JSON.stringify({}, r); }";
    json_stringify_property_list_walk => "var k = Object.keys(Array(300).fill(0)), o = Array(3000).fill({}); for (;;) { JSON.stringify(o, k); }";
    // Proxy ownKeys: the duplicate check, and the invariant check against a non-extensible target.
    proxy_own_keys_duplicate_check => "var k = Object.keys(Array(4000).fill(0)), p = new Proxy({}, { ownKeys: () => k }); for (;;) { Reflect.ownKeys(p); }";
    proxy_own_keys_invariant_check => "var k = Object.keys(Array(4000).fill(0)), t = Object.preventExtensions(Array(4000).fill(0)), p = new Proxy(t, { ownKeys: () => k.concat('length') }); for (;;) { Reflect.ownKeys(p); }";
    // Typed arrays: loops over the elements of a few million.
    typedarray_indexof_in_a_loop => "var u = new Uint8Array(1 << 22); for (;;) { u.indexOf(1); }";
    typedarray_lastindexof_in_a_loop => "var u = new Uint8Array(1 << 22); for (;;) { u.lastIndexOf(1); }";
    typedarray_includes_in_a_loop => "var u = new Uint8Array(1 << 22); for (;;) { u.includes(1); }";
    typedarray_reverse_in_a_loop => "var u = new Uint8Array(1 << 22); for (;;) { u.reverse(); }";
    // One call over a heap-sized buffer: libc moves a byte for one fuel, so the call is split with a poll between pieces.
    typedarray_fill_one_call_at_the_heap_maximum => "var u = new Uint8Array(16 << 20); for (;;) { u.fill(1); }";
    typedarray_copywithin_one_call_at_the_heap_maximum => "var u = new Uint8Array(16 << 20); for (;;) { u.copyWithin(1, 0); }";
    arraybuffer_resize_grow_one_call_at_the_heap_maximum => "var b = new ArrayBuffer(8, { maxByteLength: 16 << 20 }); for (;;) { b.resize(16 << 20); b.resize(8); }";
    arraybuffer_transfer_grow_one_call_at_the_heap_maximum => "for (;;) { new ArrayBuffer(8).transfer(16 << 20); }";
    typedarray_slice_overlapping_species_in_a_loop => "var b = new ArrayBuffer(8 << 20), u = new Uint8Array(b, 0, 4 << 20); u.constructor = { [Symbol.species]: function (n) { return new Uint8Array(b, 16, n); } }; for (;;) { u.slice(0); }";
    // Numeric keys with few significant bits: the bucket function must spread them, or a chain walk (which polls nothing) grows with the map.
    map_set_small_int_keys_in_a_loop => "var m = new Map(); for (var i = 0; i < 4095; i++) m.set(i, i); for (;;) { for (var j = 0; j < 4095; j++) m.set(j, j); }";
    set_add_1024_multiple_keys_in_a_loop => "var s = new Set(); for (var i = 0; i < 4095; i++) s.add(i * 1024); for (;;) { for (var j = 0; j < 4095; j++) s.add(j * 1024); }";
    // Keys that differ only in bits 21 to 31 of the double (consecutive IPv4 addresses, 2**30 + j) share a few buckets under a fold of the high half alone.
    set_add_consecutive_ipv4_keys_in_a_loop => "var s = new Set(); for (var i = 0; i < 1000; i++) s.add(3232235520 + i); for (;;) { for (var j = 0; j < 1000; j++) s.add(3232235520 + j); }";
    set_add_2_pow_30_plus_keys_in_a_loop => "var s = new Set(); for (var i = 0; i < 1000; i++) s.add(2 ** 30 + i); for (;;) { for (var j = 0; j < 1000; j++) s.add(2 ** 30 + j); }";
    // Two small integers packed into one number (x * 2 ** 32 + y, a row and a column, the halves of an id) differ in the high word and the
    // low bits of the low word, which a fold-then-multiply mix leaves on a few chains.
    set_add_packed_pair_keys_in_a_loop => "var s = new Set(); for (var x = 0; x < 64; x++) for (var y = 0; y < 64; y++) s.add(x * 2 ** 32 + y); for (;;) { for (var x = 0; x < 64; x++) for (var y = 0; y < 64; y++) s.add(x * 2 ** 32 + y); }";
    set_add_packed_pair_keys_8192_in_a_loop => "var s = new Set(); for (var x = 0; x < 128; x++) for (var y = 0; y < 64; y++) s.add(x * 2 ** 32 + y); for (;;) { for (var x = 0; x < 128; x++) for (var y = 0; y < 64; y++) s.add(x * 2 ** 32 + y); }";
    set_has_absent_packed_pair_key_in_a_loop => "var s = new Set(); for (var x = 0; x < 64; x++) for (var y = 0; y < 64; y++) s.add(x * 2 ** 32 + y); var k = 64 * 2 ** 32; for (;;) { s.has(k); }";
    // An absent key walks its whole bucket.
    map_has_absent_int_in_a_loop => "var m = new Map(); for (var i = 0; i < 2047; i++) m.set(i, i); for (;;) { m.has(-1); }";
    map_set_round_doubles_in_a_loop => "var m = new Map(); for (var j = 1; j <= 6000; j++) m.set(j * 2 ** 40, j); for (;;) { for (var j = 1; j <= 6000; j++) m.set(j * 2 ** 40, j); }";
    typedarray_fill_below_the_piece_in_a_loop => "var u = new Uint8Array(1 << 20); for (;;) { u.fill(1); }";
    typedarray_new_one_call_at_the_heap_maximum => "for (;;) { new Uint8Array(16 << 20); }";
    typedarray_reverse_below_chunking_in_a_loop => "var u = new Uint8Array(200000); for (;;) { u.reverse(); }";
    typedarray_fill_wide_elements_in_a_loop => "var u = new Float64Array(1 << 19); for (;;) { u.fill(1.5); }";
    // Linear string builtins over a few million characters.
    string_trim_start_long => "var s = ' '.repeat(1 << 22) + 'a'; for (;;) { s.trimStart(); }";
    string_trim_end_long => "var s = 'a' + ' '.repeat(1 << 22); for (;;) { s.trimEnd(); }";
    string_trim_one_chunk_in_a_loop => "var s = ' '.repeat(2000) + 'a' + ' '.repeat(2000); for (;;) { s.trim(); }";
    string_to_upper_case_long => "var s = 'a'.repeat(1 << 22); for (;;) { s.toUpperCase(); }";
    string_to_lower_case_wide_long => "var s = '\\u0100'.repeat(1 << 21); for (;;) { s.toLowerCase(); }";
    string_is_well_formed_wide_long => "var s = '\\u0100'.repeat(1 << 21); for (;;) { s.isWellFormed(); }";
    string_to_well_formed_wide_long => "var s = '\\u0100'.repeat(1 << 21); for (;;) { s.toWellFormed(); }";
    global_escape_long => "var s = 'a'.repeat(1 << 21); for (;;) { escape(s); }";
    global_unescape_long => "var s = '%41'.repeat(1 << 18); for (;;) { unescape(s); }";
    encode_uri_component_long => "var s = 'a'.repeat(1 << 21); for (;;) { encodeURIComponent(s); }";
    encode_uri_long => "var s = 'a'.repeat(1 << 21); for (;;) { encodeURI(s); }";
    decode_uri_component_long => "var s = '%41'.repeat(1 << 18); for (;;) { decodeURIComponent(s); }";
    decode_uri_long => "var s = '%41'.repeat(1 << 18); for (;;) { decodeURI(s); }";
    regexp_escape_long => "var s = 'a'.repeat(1 << 21); for (;;) { RegExp.escape(s); }";
}

// The same builtins over the characters that cost several times what the cells above do (ASCII, U+0100 and plain
// spaces): a weight that fits only those runs a tick over the ceiling here. Each is one input class of the site.
hot_cases! {
    string_to_upper_case_latin1_long => "var s = '\\u00e9'.repeat(1 << 21); for (;;) { s.toUpperCase(); }";
    string_to_lower_case_latin1_long => "var s = '\\u00c0'.repeat(1 << 21); for (;;) { s.toLowerCase(); }";
    string_to_upper_case_sharp_s_long => "var s = '\\u00df'.repeat(1 << 19); for (;;) { s.toUpperCase(); }";
    string_to_upper_case_ligature_long => "var s = '\\ufb03'.repeat(1 << 18); for (;;) { s.toUpperCase(); }";
    string_to_upper_case_three_wide_long => "var s = '\\u1fe7'.repeat(1 << 17); for (;;) { s.toUpperCase(); }";
    string_to_lower_case_kelvin_long => "var s = '\\u212a'.repeat(1 << 21); for (;;) { s.toLowerCase(); }";
    string_to_lower_case_sigma_pairs_long => "var s = 'a\\u03a3'.repeat(1 << 20); for (;;) { s.toLowerCase(); }";
    string_to_lower_case_sigmas_long => "var s = '\\u03a3'.repeat(1 << 19); for (;;) { s.toLowerCase(); }";
    string_trim_start_wide_space_long => "var s = '\\u3001'.padStart((1 << 21) + 1, '\\u3000'); for (;;) { s.trimStart(); }";
    string_trim_end_wide_space_long => "var s = '\\u3001'.padEnd((1 << 21) + 1, '\\ufeff'); for (;;) { s.trimEnd(); }";
    string_trim_end_line_separator_long => "var s = '\\u3001'.padEnd((1 << 21) + 1, '\\u2028'); for (;;) { s.trimEnd(); }";
    string_to_well_formed_lone_lead_long => "var s = '\\ud83da'.repeat(1 << 20); for (;;) { s.toWellFormed(); }";
    string_to_well_formed_lone_trail_long => "var s = '\\udc00a'.repeat(1 << 20); for (;;) { s.toWellFormed(); }";
    global_escape_end_of_the_set_long => "var s = '@'.repeat(1 << 21); for (;;) { escape(s); }";
    global_escape_wide_long => "var s = '\\u4e2d'.repeat(1 << 19); for (;;) { escape(s); }";
    global_escape_latin1_long => "var s = '\\u00e9'.repeat(1 << 18); for (;;) { escape(s); }";
    global_unescape_bad_sequences_long => "var s = '%4g'.repeat(1 << 18); for (;;) { unescape(s); }";
    global_unescape_lone_percent_long => "var s = '%'.repeat(1 << 21); for (;;) { unescape(s); }";
    encode_uri_component_marks_long => "var s = \"'\".repeat(1 << 21); for (;;) { encodeURIComponent(s); }";
    encode_uri_reserved_long => "var s = '#'.repeat(1 << 21); for (;;) { encodeURI(s); }";
    encode_uri_latin1_long => "var s = '\\u00ff'.repeat(1 << 17); for (;;) { encodeURI(s); }";
    regexp_escape_wide_long => "var s = '\\u0100'.repeat(1 << 20); for (;;) { RegExp.escape(s); }";
    regexp_escape_wide_mid_long => "var s = '\\u2125'.repeat(1 << 18); for (;;) { RegExp.escape(s); }";
    regexp_escape_cjk_long => "var s = '\\u4e2d'.repeat(1 << 20); for (;;) { RegExp.escape(s); }";
    regexp_escape_wide_space_long => "var s = '\\u3000'.repeat(1 << 16); for (;;) { RegExp.escape(s); }";
    regexp_escape_hex_long => "var s = ' '.repeat(1 << 19); for (;;) { RegExp.escape(s); }";
    regexp_escape_underscore_long => "var s = '_'.repeat(1 << 21); for (;;) { RegExp.escape(s); }";
    // Final sigma: the two scans over case-ignorable characters (a mark costs about 800 fuel), and a sigma's own test.
    // The text is wide throughout and made by padding, not by `+`: a rope of wide text is flattened at about 8 fuel a byte
    // and a result that turns wide late is widened in one stretch (quickjs/POLL-INVENTORY.md).
    string_to_lower_case_sigma_after_marks_long => "var s = '\\u03a3'.padStart(1 << 20, '\\u0301'); for (;;) { s.toLowerCase(); }";
    string_to_lower_case_sigma_after_apostrophes_long => "var s = '\\u03a3'.padStart(1 << 21, '\\u2019'); for (;;) { s.toLowerCase(); }";
    string_to_lower_case_sigma_before_apostrophes_long => "var s = '\\u0100\\u03a3'.padEnd(1 << 21, '\\u2019'); for (;;) { s.toLowerCase(); }";
}

// Flattening a rope costs about 1 fuel a character of 8-bit text, 16 of wide text and 36 when a leaf is 8-bit and the result wide.
hot_cases! {
    rope_flatten_wide_in_a_loop => "var a = '\\u3001'.padStart(1 << 18, '\\u3000'); for (;;) { (a + '\\u3002').charCodeAt(0); }";
    rope_flatten_mixed_width_in_a_loop => "var a = 'a'.repeat(1 << 15); for (;;) { (a + '\\u3001').charCodeAt(0); }";
    rope_flatten_8_bit_in_a_loop => "var a = 'a'.repeat(1 << 21); for (;;) { (a + 'b').charCodeAt(0); }";
}

// A heap-sized zeroing next to a scan: a piece of the zeroing and the tick it lands in must stay under the ceiling.
hot_cases! {
    typedarray_fill_then_includes_in_a_loop => "var u = new Float16Array(8 << 20); for (;;) { u.fill(0); u.includes(NaN); }";
    typedarray_new_then_indexof_in_a_loop => "var v = new Uint8Array(1 << 20); for (;;) { new Uint8Array(16 << 20); v.indexOf(1); }";
}

// Copies that were one memcpy: `with`, and the constructor of a same-type array (`new T(ta)`, `toReversed`, `toSorted`).
hot_cases! {
    typedarray_with_one_call_at_the_heap_maximum => "var u = new Uint8Array(10 << 20); for (;;) { u.with(0, 1); }";
    typedarray_new_from_typedarray_one_call_at_the_heap_maximum => "var u = new Uint8Array(10 << 20); for (;;) { new Uint8Array(u); }";
    typedarray_to_reversed_one_call_at_the_heap_maximum => "var u = new Uint8Array(10 << 20); for (;;) { u.toReversed(); }";
    typedarray_with_in_a_loop => "var u = new Uint8Array(1 << 20); for (;;) { u.with(0, 1); }";
    typedarray_new_from_typedarray_in_a_loop => "var u = new Uint8Array(1 << 20); for (;;) { new Uint8Array(u); }";
}

// Native consumers of built-in iterators: every step is polled, whatever the iterator walks. A fast array's length can
// exceed what it holds, and the typed array, string, Map and Set iterators are bounded only by the heap.
hot_cases! {
    iterator_includes_holey_fast_array => "for (;;) { var a = []; a.length = 2 ** 32 - 1; a.keys().includes(-1); }";
    iterator_includes_new_array_values => "for (;;) { new Array(2 ** 32 - 1).values().includes(1); }";
    iterator_includes_arguments => "for (;;) { (function () { arguments.length = 2 ** 32 - 1; return Array.prototype.keys.call(arguments).includes(-1); })(); }";
    iterator_sum_precise_holey_fast_array => "for (;;) { var a = []; a.length = 2 ** 32 - 1; Math.sumPrecise(a.keys()); }";
    set_is_disjoint_from_holey_fast_array_keys => "var a = []; a.length = 2 ** 32 - 1; var o = { size: 1, has() { return false; }, keys() { return a.keys(); } }; for (;;) { new Set(['x', 'y']).isDisjointFrom(o); }";
    iterator_includes_typed_array => "var u = new Uint8Array(1 << 22); for (;;) { u.values().includes(1); }";
    // An iterator over a wide string frees the one-character string each step made; with the arenas of that size class at
    // some fill levels every step rebuilt an arena. The strings kept grow by one a call, so the fill level sweeps.
    set_of_wide_string_over_a_growing_heap => "var keep = new Array(512), n = 0, s = '\\u0100'.repeat(1 << 12); for (;;) { keep[n] = String.fromCharCode(256 + n); n++; new Set(s); }";
    iterator_includes_string => "var s = 'a'.repeat(1 << 22); for (;;) { s[Symbol.iterator]().includes('b'); }";
    iterator_includes_fast_array => "var a = new Array(1 << 16).fill(0); for (;;) { a.values().includes(1); }";
    iterator_sum_precise_typed_array => "var u = new Uint8Array(1 << 22); for (;;) { Math.sumPrecise(u.values()); }";
}

// Native consumers of a built-in iterator weigh what each step makes and stores, not only the step: a collected value, an
// entries pair, a native adder (102 items a call, so that the fixed cost of a call is in the gap).
hot_cases! {
    iterator_from_wide_string_in_a_loop => "var s = '\\u0100'.repeat(102); for (;;) { Array.from(s); }";
    iterator_spread_wide_string_in_a_loop => "var s = '\\u0100'.repeat(102); for (;;) { [...s]; }";
    iterator_to_array_wide_string_in_a_loop => "var s = '\\u0100'.repeat(102); for (;;) { s[Symbol.iterator]().toArray(); }";
    aggregate_error_of_wide_string_in_a_loop => "var s = '\\u0100'.repeat(102); for (;;) { new AggregateError(s); }";
    typed_array_of_wide_string_iterable_in_a_loop => "var o = { [Symbol.iterator]: function () { return '\\u0100'.repeat(102)[Symbol.iterator](); } }; for (;;) { new Uint16Array(o); }";
    iterator_from_map_entries_in_a_loop => "var p = []; for (var j = 0; j < 102; j++) p.push([j, j]); var m = new Map(p); for (;;) { Array.from(m.entries()); }";
    iterator_spread_map_in_a_loop => "var p = []; for (var j = 0; j < 102; j++) p.push([j, j]); var m = new Map(p); for (;;) { [...m]; }";
    iterator_spread_array_entries_in_a_loop => "var a = []; for (var j = 0; j < 102; j++) a.push(j); for (;;) { [...a.entries()]; }";
    set_of_array_in_a_loop => "var a = []; for (var j = 0; j < 102; j++) a.push(j); for (;;) { new Set(a); }";
    map_of_pairs_in_a_loop => "var p = []; for (var j = 0; j < 102; j++) p.push([j, j]); for (;;) { new Map(p); }";
    map_of_map_in_a_loop => "var p = []; for (var j = 0; j < 102; j++) p.push([j, j]); var m = new Map(p); for (;;) { new Map(m); }";
    object_from_entries_of_map_in_a_loop => "var p = []; for (var j = 0; j < 102; j++) p.push([j, j]); var m = new Map(p); for (;;) { Object.fromEntries(m); }";
    object_from_entries_of_pairs_in_a_loop => "var p = []; for (var j = 0; j < 102; j++) p.push([j, j]); for (;;) { Object.fromEntries(p); }";
    weak_set_of_objects_in_a_loop => "var o = []; for (var j = 0; j < 102; j++) o.push({}); for (;;) { new WeakSet(o); }";
    map_group_by_in_a_loop => "var a = []; for (var j = 0; j < 102; j++) a.push(j); for (;;) { Map.groupBy(a, function (x) { return x & 7; }); }";
    object_group_by_in_a_loop => "var a = []; for (var j = 0; j < 102; j++) a.push(j); for (;;) { Object.groupBy(a, function (x) { return x & 7; }); }";
    object_group_by_distinct_keys_in_a_loop => "var a = []; for (var j = 0; j < 102; j++) a.push(j); for (;;) { Object.groupBy(a, function (x) { return x; }); }";
    // Small integer keys hashed into a few buckets, so the n-th insert walked a chain as long as the map.
    map_set_of_small_integers_in_a_loop => "for (;;) { var m = new Map(); for (var i = 0; i < 2000; i++) m.set(i, i); }";
    set_of_3000_integers_in_a_loop => "var a = []; for (var j = 0; j < 3000; j++) a.push(j); for (;;) { new Set(a); }";
    // The fast path of a spread and the array-like path of Array.from have no iterator step to poll.
    spread_of_a_fast_array_in_a_loop => "var a = new Array(1 << 16).fill(0); for (;;) { [...a]; }";
    array_from_arraylike_in_a_loop => "for (;;) { Array.from({ length: 1 << 16 }); }";
    array_from_arraylike_mapped_in_a_loop => "for (;;) { Array.from({ length: 1 << 16 }, function (x, i) { return i; }); }";
}

// The loop over the collected results of a global replace, with a replacement that has no `$` token.
hot_cases! {
    regexp_replace_global_plain_in_a_loop => "var s = 'ab'.repeat(3000); for (;;) { s.replace(/a/g, 'c'); }";
    // Each call finds the heap in another layout, so the small-block arenas of the substitution array fill and empty at every
    // phase within one run.
    regexp_replace_global_over_a_growing_heap => "var keep = new Array(1024), n = 0, s = 'ab'.repeat(3000); for (;;) { keep[n++] = []; keep[n++] = []; s.replace(/a/g, 'c'); }";
    regexp_replace_global_function_over_a_growing_heap => "var keep = new Array(1024), n = 0, s = 'ab'.repeat(3000); for (;;) { keep[n++] = []; keep[n++] = []; s.replace(/a/g, function () { return 'c'; }); }";
}

// The captures of a result: a loop of its own in replace and in split, as long as the result's `length`, and each one built
// by exec. A custom `exec` sets that length; a regexp with many groups makes it long.
hot_cases! {
    regexp_replace_custom_exec_long_result => "var k = 0, re = /a/g; re.exec = function () { return k++ % 2 ? null : { length: 30000, 0: 'a', index: 0 }; }; for (;;) { 'a'.replace(re, 'c'); }";
    regexp_split_custom_exec_long_result => "var h = 0; RegExp.prototype.exec = function () { if (h++ % 2) return null; this.lastIndex = 1; return { length: 30000, index: 0 }; }; for (;;) { 'ab'.split(/x/); }";
    regexp_replace_global_two_groups_in_a_loop => "var s = 'ab'.repeat(3000); for (;;) { s.replace(/(a)(x)?/g, '$1c'); }";
    regexp_replace_global_ten_groups_in_a_loop => "var s = 'ab'.repeat(3000); for (;;) { s.replace(/(a)(x)?(x)?(x)?(x)?(x)?(x)?(x)?(x)?(x)?/g, '$1c'); }";
    regexp_replace_global_named_group_in_a_loop => "var s = 'ab'.repeat(3000); for (;;) { s.replace(/(?<n>a)/g, '$<n>c'); }";
    regexp_replace_global_forty_groups_function_in_a_loop => "var s = 'ab'.repeat(3000), re = new RegExp('(a)' + '(x)?'.repeat(39), 'g'); for (;;) { s.replace(re, function () { return 'c'; }); }";
    // Twenty alternatives, so 19 of the 20 captures of a result are undefined: the release weighs each of them like a string it
    // frees, and the floor holds that overcharge to a tick that still costs what a tick must.
    regexp_replace_global_alternation_of_twenty_groups_function_in_a_loop => "var s = 'abcdefghijklmnopqrst'.repeat(150), re = new RegExp('abcdefghijklmnopqrst'.split('').map(function (c) { return '(' + c + ')'; }).join('|'), 'g'); for (;;) { s.replace(re, function () { return 'x'; }); }";
    regexp_replace_global_ten_named_groups_function_in_a_loop => "var s = 'ab'.repeat(3000), re = /(?<a>a)(?<b>x)?(?<c>x)?(?<d>x)?(?<e>x)?(?<f>x)?(?<g>x)?(?<h>x)?(?<i>x)?(?<j>x)?/g; for (;;) { s.replace(re, function () { return 'c'; }); }";
    regexp_split_ten_groups_in_a_loop => "var s = 'ab'.repeat(3000); for (;;) { s.split(/(a)(x)?(x)?(x)?(x)?(x)?(x)?(x)?(x)?(x)?/); }";
    // With the d flag each capture also builds its [start, end] array (and a named one its indices.groups property).
    regexp_exec_indices_two_groups_in_a_loop => "var s = 'ab'.repeat(3000), re = /(a)(b)/dg; for (;;) { re.lastIndex = 0; while (re.exec(s) !== null) {} }";
    regexp_exec_indices_named_groups_in_a_loop => "var s = 'a'.repeat(512), re = new RegExp(Array.from({ length: 64 }, function (_, i) { return '(?<n' + i + '>a)'; }).join(''), 'dg'); for (;;) { re.lastIndex = 0; while (re.exec(s) !== null) {} }";
}

// A pattern of thousands of back-references to a capture of 33 to 64 bytes: each that matches is a step. (A capture of 32
// bytes or less costs about what a few literals do and is not charged; a chain of them is the straight-line residual.)
hot_cases! {
    regexp_short_back_references => "var re = new RegExp('(a{64})' + '\\\\1'.repeat(20000)), s = 'a'.repeat(64 * 20001); for (;;) { re.test(s); }";
}

// Sites the cells above did not separate from their mutants: a lookup charge the extensible target hides from the scan
// charge, and the member poll of an object that holds every key listed.
hot_cases! {
    proxy_own_keys_lookup_of_extensible_target => "var t = JSON.parse('{\"k' + Object.keys(Array(13000).fill(0)).join('\":0,\"k') + '\":0}'); var p = new Proxy(t, { ownKeys: () => [] }); for (;;) { Reflect.ownKeys(p); }";
    json_stringify_property_list_members => "var k = Object.keys(Array(300).fill(0)), m = {}; for (var i = 0; i < k.length; i++) m[k[i]] = i; var o = Array(3000).fill(m); for (;;) { JSON.stringify(o, k); }";
    // Object.keys charges the value it builds for each key, for every object (the object is parsed: inserting that many
    // properties one at a time leaves a gap of its own).
    object_keys_of_a_large_object => "var o = JSON.parse('{\"k' + Object.keys(Array(13000).fill(0)).join('\":0,\"k') + '\":0}'); for (;;) { Object.keys(o); }";
}

hot_cases! {
    // The pattern is compiled once, outside the loop: `source` walks it on every read.
    regexp_source_long_in_a_loop => "var re = new RegExp('a/'.repeat(1 << 13)); for (;;) { re.source; }";
    regexp_escape_in_a_loop => "var s = 'a'.repeat(1 << 14); for (;;) { RegExp.escape(s); }";
}

// Tiny inputs in a loop to the builtins the sweep patched: a charge for work not done would show here as a tick that costs
// too little fuel (ADR-0182 D3's floor).
floor_cases! {
    for_of_tiny_in_a_loop => "var a = [1, 2, 3]; for (;;) { for (var x of a) {} }";
    typedarray_indexof_tiny_in_a_loop => "var u = new Uint8Array(4); for (;;) { u.indexOf(1); }";
    typedarray_includes_tiny_in_a_loop => "var u = new Uint8Array(4); for (;;) { u.includes(1); }";
    typedarray_lastindexof_tiny_in_a_loop => "var u = new Uint8Array(4); for (;;) { u.lastIndexOf(1); }";
    typedarray_reverse_tiny_in_a_loop => "var u = new Uint8Array(4); for (;;) { u.reverse(); }";
    typedarray_fill_tiny_in_a_loop => "var u = new Uint8Array(4); for (;;) { u.fill(1); }";
    typedarray_copywithin_tiny_in_a_loop => "var u = new Uint8Array(4); for (;;) { u.copyWithin(0, 1); }";
    typedarray_set_typedarray_tiny_in_a_loop => "var u = new Uint8Array(4), v = new Uint8Array(4); for (;;) { u.set(v); }";
    arraybuffer_resize_tiny_in_a_loop => "var b = new ArrayBuffer(4, { maxByteLength: 8 }); for (;;) { b.resize(8); b.resize(4); }";
    string_trim_tiny_in_a_loop => "for (;;) { ' a '.trim(); }";
    string_to_upper_case_tiny_in_a_loop => "for (;;) { 'a'.toUpperCase(); }";
    string_to_lower_case_tiny_in_a_loop => "for (;;) { 'A'.toLowerCase(); }";
    string_is_well_formed_tiny_in_a_loop => "for (;;) { '\\u0100'.isWellFormed(); }";
    string_to_well_formed_tiny_in_a_loop => "for (;;) { '\\u0100'.toWellFormed(); }";
    global_escape_tiny_in_a_loop => "for (;;) { escape('a b'); }";
    global_unescape_tiny_in_a_loop => "for (;;) { unescape('%41'); }";
    encode_uri_component_tiny_in_a_loop => "for (;;) { encodeURIComponent('a b'); }";
    encode_uri_tiny_in_a_loop => "for (;;) { encodeURI('a b'); }";
    decode_uri_component_tiny_in_a_loop => "for (;;) { decodeURIComponent('%41'); }";
    regexp_source_tiny_in_a_loop => "var re = /a\\/b/; for (;;) { re.source; }";
    regexp_escape_tiny_in_a_loop => "for (;;) { RegExp.escape('a.b'); }";
}

// Sites that call back into JS or walk an object a hook could change: the interrupt error must run no script and the call
// must answer `cpu-budget`.
reentrancy_cases! {
    // The array iterator reads the array-like's length at each step, so a hook can end the walk the builtin is in.
    reentrancy_iterator_step => "(function () { globalThis.o = { length: 2 ** 53 - 1 }; return Array.prototype.keys.call(o); })()", "o.length = 0", "v.includes(-1)";
    reentrancy_json_sparse_replacer_array => "new Array(300000000)", "v.length = 0", "JSON.stringify({}, v)";
    reentrancy_proxy_own_keys => "(function () { var k = []; for (var i = 0; i < 4000; i++) k.push('' + i); globalThis.k = k; return new Proxy({}, { ownKeys: () => k }); })()", "k.length = 0", "Reflect.ownKeys(v)";
    reentrancy_regexp_replace_delete => big!(15), "void 0", "v.replace(/a(?:a{0,4000}b)?/g, '')";
    reentrancy_regexp_back_reference => big!(14), "void 0", "/(a*)\\1b/.test(v)";
    reentrancy_regexp_short_back_references => "(function () { globalThis.re = new RegExp('(a{64})' + '\\\\1'.repeat(12000), 'i'); var s = 'a'; while (s.length < (1 << 20)) s = s + s; return s; })()", "void 0", "re.test(v)";
    // A native consumer of a built-in iterator, bare and under a catch that must not run.
    reentrancy_iterator_holey_fast_array => "(function () { globalThis.a = []; a.length = 2 ** 32 - 1; return a.keys(); })()", "a.length = 0", "v.includes(-1)";
    reentrancy_iterator_holey_fast_array_caught => "(function () { globalThis.a = []; a.length = 2 ** 32 - 1; return a.keys(); })()", "a.length = 0", "try { v.includes(-1); } catch (e) { log('cb'); }";
    reentrancy_iterator_arguments => "(function () { globalThis.o = (function () { arguments.length = 2 ** 32 - 1; return arguments; })(); return Array.prototype.keys.call(o); })()", "o.length = 0", "v.includes(-1)";
    reentrancy_iterator_typed_array => "new Uint8Array(1 << 22).values()", "void 0", "v.includes(1)";
    // One 4 MiB call can stay under the cap at a coarse calibration; a loop of them trips it anywhere in D3's window.
    reentrancy_typedarray_fill => "new Uint8Array(1 << 22)", "v.buffer.transfer()", "for (var j = 0; j < 100; j++) v.fill(7)";
    reentrancy_typedarray_copywithin => "new Uint8Array(1 << 22)", "v.buffer.transfer()", "for (var j = 0; j < 100; j++) v.copyWithin(0, 1)";
    reentrancy_typedarray_slice => "new Uint8Array(1 << 22)", "v.buffer.transfer()", "for (var j = 0; j < 100; j++) v.slice()";
}

/// The victims of the sweep's reentrancy cells, built by code the 3-tick cap cannot trip in: a cell that ended in its own
/// setup would answer `cpu-budget` without reaching the builtin it is about.
fn the_sweep_victims_finish_under_the_tick_cap() {
    let Some(sh) = shared() else { return };
    for (name, build) in [
        ("holey fast array iterator", "(function () { globalThis.a = []; a.length = 2 ** 32 - 1; return a.keys(); })()"),
        ("arguments iterator", "(function () { globalThis.o = (function () { arguments.length = 2 ** 32 - 1; return arguments; })(); return Array.prototype.keys.call(o); })()"),
        ("short back-reference pattern", "(function () { globalThis.re = new RegExp('(a{64})' + '\\\\1'.repeat(12000), 'i'); var s = 'a'; while (s.length < (1 << 20)) s = s + s; return s; })()"),
        ("4 MiB typed array iterator", "new Uint8Array(1 << 22).values()"),
        ("forward back-reference pattern", r#"(function () { return '\\k<a>'.repeat(16000) + '(?<a>x)'; })()"#),
        ("28-doubling rope", "(function () { var r = 'ab'; for (var i = 0; i < 28; i++) r = r + r; return r.length; })()"),
        ("array-like iterator", "(function () { globalThis.o = { length: 2 ** 53 - 1 }; return Array.prototype.keys.call(o); })()"),
        ("sparse replacer array", "new Array(300000000)"),
        ("proxy over distinct keys", "(function () { var k = []; for (var i = 0; i < 4000; i++) k.push('' + i); globalThis.k = k; return new Proxy({}, { ownKeys: () => k }); })()"),
        ("2**15 string", big!(15)),
        ("2**14 string", big!(14)),
        ("4 MiB typed array", "new Uint8Array(1 << 22)"),
        ("4 MiB array buffer", "new ArrayBuffer(1 << 22)"),
        ("resizable array buffer", "new ArrayBuffer(1, { maxByteLength: 1 << 22 })"),
    ] {
        let r = run_with_ticks(sh, &format!("var v = {build}; function invoke(i){{ return 'done'; }}"), None, Some(3));
        assert!(builder_ok(&r), "the {name} victim does not finish under the 3-tick cap: {}", r.answer);
    }
}

// Tiny inputs whose loop is over the ceiling before the site runs: the call's own allocation (an iterator, a Set, a regexp
// match, a JSON object, a typed array) is more than 1,000 fuel a unit and no poll charges it (#1490). The floor is what a
// charge at the site could break.
floor_only_cases! {
    iterator_includes_tiny_in_a_loop => "for (;;) { [1].values().includes(2); }";
    iterator_drop_tiny_in_a_loop => "for (;;) { [1, 2, 3].values().drop(1).next(); }";
    iterator_sum_precise_tiny_in_a_loop => "for (;;) { Math.sumPrecise([1, 2]); }";
    set_union_tiny_in_a_loop => "for (;;) { new Set([1]).union(new Set([2])); }";
    set_is_disjoint_from_setlike_tiny_in_a_loop => "var o = { size: 0, has() {}, keys: () => [1].values() }; for (;;) { new Set([1]).isDisjointFrom(o); }";
    regexp_replace_delete_tiny_in_a_loop => "for (;;) { 'ab'.replace(/a/g, ''); }";
    regexp_back_reference_tiny_in_a_loop => "for (;;) { /(a)\\1/.test('aa'); }";
    regexp_named_back_reference_tiny_in_a_loop => "for (;;) { /(?<x>a)\\k<x>/.test('aa'); }";
    regexp_split_tiny_in_a_loop => "for (;;) { 'a,b'.split(/,/); }";
    regexp_match_global_tiny_in_a_loop => "for (;;) { 'aa'.match(/a/g); }";
    regexp_replace_global_tiny_in_a_loop => "for (;;) { 'aa'.replace(/a/g, 'b'); }";
    regexp_match_all_tiny_in_a_loop => "for (;;) { for (var m of 'aa'.matchAll(/a/g)) {} }";
    substitution_named_group_tiny_in_a_loop => "for (;;) { 'x'.replace(/(?<a>x)/, '$<a>'); }";
    substitution_unterminated_named_group_tiny_in_a_loop => "for (;;) { 'x'.replace(/(?<a>x)/, '$<'); }";
    substitution_per_match_tiny_in_a_loop => "for (;;) { 'aa'.replace(/a(b)?/g, '$1$&'); }";
    json_stringify_replacer_array_tiny_in_a_loop => "var o = { a: 1 }, k = ['a']; for (;;) { JSON.stringify(o, k); }";
    proxy_own_keys_tiny_in_a_loop => "var p = new Proxy({}, { ownKeys: () => ['a', 'b'] }); for (;;) { Reflect.ownKeys(p); }";
    proxy_own_keys_invariant_tiny_in_a_loop => "var p = new Proxy(Object.preventExtensions({ a: 1 }), { ownKeys: () => ['a'] }); for (;;) { Reflect.ownKeys(p); }";
    typedarray_slice_tiny_in_a_loop => "var u = new Uint8Array(4); for (;;) { u.slice(); }";
    arraybuffer_slice_tiny_in_a_loop => "var b = new ArrayBuffer(4); for (;;) { b.slice(1); }";
    arraybuffer_transfer_tiny_in_a_loop => "var b = new ArrayBuffer(4); for (;;) { b = b.transfer(); }";
    decode_uri_tiny_in_a_loop => "for (;;) { decodeURI('%41'); }";
}

// Copies and fills over 4 MiB cost about a fuel a byte on this build, so they are visible to the gap and need no other shape.
hot_cases! {
    typedarray_fill_in_a_loop => "var u = new Uint8Array(1 << 22); for (;;) { u.fill(7); }";
    typedarray_copywithin_in_a_loop => "var u = new Uint8Array(1 << 22); for (;;) { u.copyWithin(0, 1); }";
    typedarray_slice_in_a_loop => "var u = new Uint8Array(1 << 22); for (;;) { u.slice(); }";
    typedarray_set_typedarray_in_a_loop => "var u = new Uint8Array(1 << 21), v = new Uint8Array(1 << 21); for (;;) { u.set(v); }";
    arraybuffer_slice_in_a_loop => "var b = new ArrayBuffer(1 << 22); for (;;) { b.slice(1); }";
    arraybuffer_resize_in_a_loop => "var b = new ArrayBuffer(1, { maxByteLength: 1 << 22 }); for (;;) { b.resize(1 << 22); b.resize(1); }";
    // A transfer that keeps the length reuses the backing buffer; changing it reallocates and zero-fills.
    arraybuffer_transfer_in_a_loop => "var b = new ArrayBuffer(1 << 22); for (;;) { b = b.transfer(1); b = b.transfer(1 << 22); }";
}

/// The largest N the two-slot ping-pong builds under the 24 MiB QuickJS heap: the slots are each N bytes and both are live while
/// the second is made, so 12 MiB less 128 KiB fits and 12 MiB less 64 KiB runs out of memory in the setup (the counting
/// allocator charges every block its rounded size and 8 bytes more).
const PING_PONG_BYTES: u64 = (12 << 20) - 131072;

/// The statements of a loop that makes a realloc move the block on every iteration (dlmalloc best-fits a small request
/// into the smallest free chunk that holds it):
/// - Two `n`-byte slots, each ended by a small barrier, the second free; the victim `b` sits in the first.
/// - Each pass shrinks `b` by `g`, so the tail is a free chunk between `b` and its barrier, and drops a blocker into it
///   (over 512 bytes, so it comes from libc and not from the arena), freeing the previous pass's blocker.
/// - Growing back then cannot extend in place and moves into the other slot, which the freed blocker and old block restored.
///
/// `blocker` off leaves the tail free, so the same loop grows in place: the control that shows the blocker is what moves it.
/// `catching` wraps the loop in a `try/catch` that swallows what it can.
fn ping_pong_script(op: &str, n: u64, g: u64, iters: u64, blocker: bool, catching: bool) -> String {
    let blk = if blocker { format!("k = new ArrayBuffer({});", g - 96) } else { String::new() };
    let (make, shrink, grow) = match op {
        "resize" => (
            format!("new ArrayBuffer({n}, {{ maxByteLength: {n} }})"),
            format!("b.resize({});", n - g),
            format!("b.resize({n});"),
        ),
        "transfer" => {
            (format!("new ArrayBuffer({n})"), format!("b = b.transfer({});", n - g), format!("b = b.transfer({n});"))
        }
        _ => (
            format!("new ArrayBuffer({n})"),
            format!("b = b.transferToFixedLength({});", n - g),
            format!("b = b.transferToFixedLength({n});"),
        ),
    };
    let setup = format!("var b = {make}; var pa = new ArrayBuffer(1024); var slot = new ArrayBuffer({n}); var pb = new ArrayBuffer(1024); slot = null; var k = null;");
    let lp = format!("for (var q = 0; q < {iters}; q++) {{ {shrink} {blk} {grow} }}");
    if catching {
        format!("{setup} try {{ {lp} }} catch (e) {{ return 'caught'; }}")
    } else {
        format!("{setup} {lp}")
    }
}

/// Fuel one pass of the loop spends, from runs of different lengths (setup and start-up cancel).
fn ping_pong_fuel_per_pass(sh: &Shared, op: &str, g: u64, blocker: bool) -> u64 {
    let fuel = |iters: u64| {
        let r = run(
            sh,
            &format!(
                "function invoke(i){{ {} return 'done'; }}",
                ping_pong_script(op, PING_PONG_BYTES, g, iters, blocker, false)
            ),
            None,
        );
        assert!(
            r.answer.contains("Ok(Some"),
            "{op}: the ping-pong setup must fit the heap and finish, got: {}",
            r.answer
        );
        r.fuel_used
    };
    (fuel(16) - fuel(4)) / 12
}

/// Each pass grows a block that moves. The block must be shown moving first, since the bound below holds nothing otherwise:
/// a pass costs about the copy plus the blocker's zeroing, the control without a blocker only the zeroing of the grown bytes.
/// Then the loop runs to the fuel limit and the largest fuel gap between clock reads must be one copy plus the 8M fuel of
/// charged work a tick can have in progress, so a moved copy that goes uncharged (a chain of moves between reads) fails.
/// `g` is the shrink and so the growth of each pass: 4 KiB takes the one-charge exit, over 1 MiB the chunked-zeroing branch.
fn ping_pong_gap(op: &str, g: u64) {
    let Some(sh) = shared() else { return };
    let n = PING_PONG_BYTES;
    let moved = ping_pong_fuel_per_pass(sh, op, g, true);
    let stays = ping_pong_fuel_per_pass(sh, op, g, false);
    eprintln!("ping-pong {op} g={g}: {moved} fuel a pass with the blocker, {stays} without (N = {n})");
    assert!(
        stays <= 2 * g + 20_000,
        "{op}: the control without a blocker spends {stays} fuel a pass: it moves too, so the blocker proves nothing"
    );
    assert!(
        moved - stays >= n - g,
        "{op}: the blocker adds {} fuel a pass, under the {} bytes a move copies and the blocker zeroes: the block does not move",
        moved.saturating_sub(stays),
        n - g
    );

    let script = format!(
        "function invoke(i){{ {WARMUP}log('hot'); {} return 'done'; }}",
        ping_pong_script(op, n, g, 1_000_000, true, false)
    );
    let r = run(sh, &script, None);
    assert!(r.marker.is_some(), "{op}: the log('hot') marker never fired ({})", r.outcome);
    assert!(
        matches!(r.outcome, Outcome::OutOfFuel),
        "{op}: the loop must run to the fuel safety net, got: {}",
        r.outcome
    );
    let gap = max_gap(&r);
    // One tick of charged work in progress (up to 8M fuel), the copy, and a margin for the zeroing and loop work between the
    // last clock read and the move (a few hundred thousand fuel at most).
    let bound = 8_000_000 + n + 1_000_000;
    eprintln!("ping-pong {op} g={g}: max gap {gap} fuel over {} reads (bound {bound})", r.reads.len());
    assert!(
        gap <= bound,
        "{op}: max gap {gap} fuel between clock reads exceeds {bound}: the moved copy is not charged ({} reads)",
        r.reads.len()
    );
}

/// A shrink and growth per pass over the 1 MiB chunk, so the grow after a move zeroes in chunks and charges the copy there.
const CHUNKED_GROWTH: u64 = 2 << 20;

fn arraybuffer_resize_moving_every_pass() {
    ping_pong_gap("resize", 4096);
}

fn arraybuffer_transfer_moving_every_pass() {
    ping_pong_gap("transfer", 4096);
}

fn arraybuffer_transfer_to_fixed_length_moving_every_pass() {
    ping_pong_gap("transferToFixedLength", 4096);
}

fn arraybuffer_resize_moving_every_pass_with_chunked_growth() {
    ping_pong_gap("resize", CHUNKED_GROWTH);
}

fn arraybuffer_transfer_moving_every_pass_with_chunked_growth() {
    ping_pong_gap("transfer", CHUNKED_GROWTH);
}

fn arraybuffer_transfer_to_fixed_length_moving_every_pass_with_chunked_growth() {
    ping_pong_gap("transferToFixedLength", CHUNKED_GROWTH);
}

/// A moved copy is charged at the call's exit, so under an embedder's tick cap a loop of moves trips it. 4 MiB slots keep the
/// setup under the cap (their zeroing is charged too); each pass then charges a 4 MiB copy, over half a tick.
fn ping_pong_trip(op: &str, g: u64) {
    let Some(sh) = shared() else { return };
    let n: u64 = 4 << 20;
    let cap = Some(3);
    let script = |iters: u64, blocker: bool, catching: bool| {
        format!("function invoke(i){{ {} return 'done'; }}", ping_pong_script(op, n, g, iters, blocker, catching))
    };
    // The setup and a loop that grows in place finish under the cap: only a move is charged for its copy.
    for (what, s) in [("setup alone", script(0, true, false)), ("in-place loop", script(100, false, false))] {
        let r = run_with_ticks(sh, &s, None, cap);
        assert!(r.answer.contains("Ok(Some"), "{op} {what}: must finish under a 3-tick cap, got: {}", r.answer);
    }
    // Proof the cell reaches the charge: the same loop on a host with no cap finishes, so only the cap ends it.
    let r = run(sh, &script(100, true, false), None);
    assert!(r.answer.contains("Ok(Some"), "{op}: the moving loop finishes without a cap, got: {}", r.answer);
    // Bare, and caught: a `try/catch` around the loop must not stop the interrupt.
    for (what, catching) in [("bare", false), ("caught", true)] {
        let r = run_with_ticks(sh, &script(100, true, catching), None, cap);
        assert!(
            r.answer.contains("cpu-budget"),
            "{op} {what}: a loop of moved reallocs must be cut off with cpu-budget under a 3-tick cap, got: {}",
            r.answer
        );
    }
}

fn arraybuffer_resize_moves_trip_the_tick_cap() {
    ping_pong_trip("resize", 4096);
}

fn arraybuffer_transfer_moves_trip_the_tick_cap() {
    ping_pong_trip("transfer", 4096);
}

fn arraybuffer_transfer_to_fixed_length_moves_trip_the_tick_cap() {
    ping_pong_trip("transferToFixedLength", 4096);
}

/// The verb fuel a call gets by default (`DEFAULT_VERB_FUEL`): a Map built from a few thousand small ints must fit it.
const DEFAULT_VERB_FUEL: u64 = 200_000_000;

/// Building a map of numbers is linear work. With few distinct buckets each insert walks a chain as long as the map, so a
/// few thousand keys cost hundreds of millions of fuel and a default-fuel verb dies building one.
fn map_build_fits_the_default_fuel(name: &str, body: &str) {
    let Some(sh) = shared() else { return };
    let r = run(sh, &format!("function invoke(i){{ {body} return 'done'; }}"), None);
    assert!(r.answer.contains("Ok(Some"), "{name}: the build must finish, got: {}", r.answer);
    assert!(
        r.fuel_used < DEFAULT_VERB_FUEL,
        "{name}: the build spent {} fuel, over the {DEFAULT_VERB_FUEL} a verb gets by default",
        r.fuel_used
    );
}

fn map_of_4095_small_int_keys_builds_within_the_default_fuel() {
    map_build_fits_the_default_fuel(
        "4095 small ints",
        "var m = new Map(); for (var i = 0; i < 4095; i++) m.set(i, i);",
    );
}

fn set_of_4095_multiples_of_1024_builds_within_the_default_fuel() {
    map_build_fits_the_default_fuel(
        "4095 multiples of 1024",
        "var s = new Set(); for (var i = 0; i < 4095; i++) s.add(i * 1024);",
    );
}

fn map_of_6000_round_doubles_builds_within_the_default_fuel() {
    map_build_fits_the_default_fuel(
        "6000 round doubles",
        "var m = new Map(); for (var j = 1; j <= 6000; j++) m.set(j * 2 ** 40, j);",
    );
}

// A global replace releases its results from the end, and the release frees every capture string only that result holds: many
// participating captures a result, many results (250 results of 255 strings each, in one run no poll covers). The count keeps the
// release weight the longest stretch: a collection pass over more live captures is its own unpolled stretch (#1473).
hot_cases! {
    regexp_replace_global_254_captures_in_a_loop => "var re = new RegExp('(a)'.repeat(254), 'g'), s = 'a'.repeat(254 * 250); for (;;) { s.replace(re, 'x'); }";
    regexp_replace_global_254_captures_function_in_a_loop => "var re = new RegExp('(a)'.repeat(254), 'g'), s = 'a'.repeat(254 * 250); for (;;) { s.replace(re, function () { return 'x'; }); }";
}

// The string a replacer returns is copied into the output as long as it is, and the heap alone bounds its length. A short replace
// in a loop never reaches the output loop's poll, so the copy is the stretch. Narrow and wide (two-byte) results, 64 KiB and 1 MiB.
hot_cases! {
    regexp_replace_function_result_64k_in_a_loop => "var big = 'x'.repeat(1 << 16); for (;;) { 'a'.replace(/a/g, function () { return big; }); }";
    regexp_replace_function_result_1m_in_a_loop => "var big = 'x'.repeat(1 << 20); for (;;) { 'a'.replace(/a/g, function () { return big; }); }";
    regexp_replace_function_result_wide_64k_in_a_loop => "var big = '\\u0100'.repeat(1 << 16); for (;;) { 'a'.replace(/a/g, function () { return big; }); }";
    regexp_replace_function_result_wide_1m_in_a_loop => "var big = '\\u0100'.repeat(1 << 20); for (;;) { 'a'.replace(/a/g, function () { return big; }); }";
    // The same append for a wide haystack, a non-global regexp and a string pattern.
    regexp_replace_function_result_into_wide_output_in_a_loop => "var big = 'x'.repeat(1 << 16); for (;;) { '\\u0100'.replace(/\\u0100/g, function () { return big; }); }";
    regexp_replace_function_result_non_global_in_a_loop => "var big = 'x'.repeat(1 << 16); for (;;) { 'a'.replace(/a/, function () { return big; }); }";
    string_replace_function_result_in_a_loop => "var big = 'x'.repeat(1 << 16); for (;;) { 'a'.replace('a', function () { return big; }); }";
}

// Three native loops poll once per 32 and debit nothing after the loop, so a call under one chunk is never charged. Each cell
// has a control one element (or result) past the chunk, which polls inside the call and stays under the ceiling: the call is
// the same but for the tail, so the interpreter's own units in the loop do not explain the gap.
hot_cases! {
    spread_of_a_31_element_array_in_a_loop => "var a = new Array(31).fill(1); for (;;) { [...a]; }";
    spread_of_a_32_element_array_in_a_loop => "var a = new Array(32).fill(1); for (;;) { [...a]; }";
    control_spread_of_a_33_element_array_in_a_loop => "var a = new Array(33).fill(1); for (;;) { [...a]; }";
    array_from_31_element_arraylike_in_a_loop => "var a = { length: 31 }; for (var j = 0; j < 31; j++) a[j] = j; for (;;) { Array.from(a); }";
    control_array_from_33_element_arraylike_in_a_loop => "var a = { length: 33 }; for (var j = 0; j < 33; j++) a[j] = j; for (;;) { Array.from(a); }";
    // 255-character replacements: shorter, the output loop's own units are a smaller share of the call; 256 and longer, the
    // copy earns the units. 31 results are one short of the loop's poll, so the debit after the loop (31 x 8 units) is the
    // whole charge of the output loop.
    regexp_replace_global_31_results_in_a_loop => "var s = 'a'.repeat(31), t = 'b'.repeat(255); for (;;) { s.replace(/a/g, t); }";
    control_regexp_replace_global_33_results_in_a_loop => "var s = 'a'.repeat(33), t = 'b'.repeat(255); for (;;) { s.replace(/a/g, t); }";
}

// exec with the d flag adds each named group to `groups` and to `indices.groups`, and each add is matched against the earlier
// properties: the work grows with the group count, not by a flat amount, so the weight of a group grows with the groups before
// it. 254 groups stay at 8.5M fuel between reads; a flat charge a group leaves 12.1M, over the ceiling.
hot_cases! {
    regexp_exec_indices_254_named_groups_in_a_loop => "var s = 'a'.repeat(254), re = new RegExp(Array.from({ length: 254 }, function (_, i) { return '(?<n' + i + '>a)'; }).join(''), 'd'); for (;;) { re.exec(s); }";
}

// An argument list built from an array or array-like (`apply`, `Reflect.apply`, `Reflect.construct`): a holey array is read one
// index at a time through the generic property read (390 fuel an index, 284 for an array-like), a dense fast array is copied
// at 67 fuel an element. The list is polled every 32 elements at 20 and 3 units a chunk, so a list of 60,000 stays under
// the ceiling and every tick still costs the floor or more.
hot_cases! {
    function_apply_holey_array_in_a_loop => "var holes = new Array(60000); function f() {} for (;;) { f.apply(null, holes); }";
    reflect_apply_holey_array_in_a_loop => "var holes = new Array(60000); function f() {} for (;;) { Reflect.apply(f, null, holes); }";
    reflect_construct_holey_array_in_a_loop => "var holes = new Array(60000); function f() {} for (;;) { Reflect.construct(f, holes); }";
    function_apply_arraylike_in_a_loop => "var like = { length: 60000 }; function f() {} for (;;) { f.apply(null, like); }";
    function_apply_dense_array_in_a_loop => "var d = new Array(60000).fill(0); function f() {} for (;;) { f.apply(null, d); }";
}

// The TypedArray constructors from an array-like and from a typed array of another element type, and TypedArray.from,
// read and convert every element in one native loop. An array-like with no iterator is read one index at a time through
// the generic property read, a typed array through a conversion per element, so a source of a million elements is a
// stretch of hundreds of millions of fuel with no clock read.
hot_cases! {
    typedarray_new_from_arraylike_holes_in_a_loop => "for (;;) { new Uint8Array({ length: 1 << 20 }); }";
    typedarray_new_from_arraylike_holes_4m => "new Uint8Array({ length: 4 << 20 }); for (;;) {}";
    typedarray_new_from_arraylike_data_in_a_loop => "var o = { length: 1 << 15 }; for (var j = 0; j < (1 << 15); j++) o[j] = j & 255; for (;;) { new Uint8Array(o); }";
    typedarray_new_from_arraylike_wide_elements_in_a_loop => "for (;;) { new Float64Array({ length: 1 << 19 }); }";
    // An Array whose iterator is removed takes the array-like path: a dense one and a holey one.
    typedarray_new_from_dense_array_without_iterator_in_a_loop => "var a = new Array(1 << 17).fill(1); a[Symbol.iterator] = undefined; for (;;) { new Uint8Array(a); }";
    typedarray_new_from_holey_array_without_iterator_in_a_loop => "var a = new Array(1 << 20); a[Symbol.iterator] = undefined; for (;;) { new Uint8Array(a); }";
    typedarray_new_from_typedarray_u8_to_f64_in_a_loop => "var u = new Uint8Array(2 << 20); for (;;) { new Float64Array(u); }";
    typedarray_new_from_typedarray_u8_to_u16_in_a_loop => "var u = new Uint8Array(2 << 20); for (;;) { new Uint16Array(u); }";
    typedarray_new_from_typedarray_f64_to_i32_in_a_loop => "var f = new Float64Array(1 << 20); for (;;) { new Int32Array(f); }";
    typedarray_new_from_typedarray_f64_to_f16_in_a_loop => "var f = new Float64Array(1 << 20); for (;;) { new Float16Array(f); }";
    typedarray_new_from_typedarray_i32_to_u8c_in_a_loop => "var i = new Int32Array(1 << 20); for (;;) { new Uint8ClampedArray(i); }";
    // The two BigInt types are different element types: the copy converts each element.
    typedarray_new_from_typedarray_bigint_to_biguint_in_a_loop => "var b = new BigInt64Array(1 << 19); for (;;) { new BigUint64Array(b); }";
    typedarray_from_arraylike_in_a_loop => "for (;;) { Uint8Array.from({ length: 1 << 20 }); }";
    typedarray_from_typedarray_in_a_loop => "var u = new Uint8Array(1 << 17); for (;;) { Uint8Array.from(u); }";
    typedarray_from_array_in_a_loop => "var a = new Array(1 << 16).fill(1); for (;;) { Uint8Array.from(a); }";
    // `of` stores its arguments one at a time; an apply list is at most 65,535 long.
    typedarray_of_many_arguments_in_a_loop => "var a = new Array(60000).fill(1); for (;;) { Uint8Array.of.apply(Uint8Array, a); }";
    // 31 elements are one short of a chunk of 32: the debit after the last poll is the whole charge of the call.
    typedarray_new_from_31_element_arraylike_in_a_loop => "var a = { length: 31 }; for (var j = 0; j < 31; j++) a[j] = j; for (;;) { new Uint8Array(a); }";
    control_typedarray_new_from_33_element_arraylike_in_a_loop => "var a = { length: 33 }; for (var j = 0; j < 33; j++) a[j] = j; for (;;) { new Uint8Array(a); }";
    typedarray_new_from_31_element_typedarray_in_a_loop => "var u = new Uint8Array(31); for (;;) { new Float64Array(u); }";
    control_typedarray_new_from_33_element_typedarray_in_a_loop => "var u = new Uint8Array(33); for (;;) { new Float64Array(u); }";
    typedarray_from_31_element_arraylike_in_a_loop => "var a = { length: 31 }; for (var j = 0; j < 31; j++) a[j] = j; for (;;) { Uint8Array.from(a); }";
    control_typedarray_from_33_element_arraylike_in_a_loop => "var a = { length: 33 }; for (var j = 0; j < 33; j++) a[j] = j; for (;;) { Uint8Array.from(a); }";
}

// The live source stays under 128 Ki elements in these cells: a collection pass over more is its own unpolled stretch (#1473).
// An iterable source is collected into an array, copied into the typed array and the array freed: the copy and the free
// are polled in chunks. A same-type copy is a charged memmove and stays a control.
hot_cases! {
    typedarray_new_from_iterable_of_64k_in_a_loop => "var s = '\\u0100'.repeat(65536), o = { [Symbol.iterator]() { return s[Symbol.iterator](); } }; for (;;) { new Uint16Array(o); }";
    control_typedarray_new_from_typedarray_same_type_in_a_loop => "var u = new Float64Array(1 << 20); for (;;) { new Float64Array(u); }";
}

// A throw leaves the array an iterable was collected into to be freed, 64 Ki strings in each of these: the free is
// polled in chunks on this path too. The strings are not objects, so the cells do not also meet a collection pass.
hot_cases! {
    typedarray_from_mapfn_throwing_on_the_last_of_64k_in_a_loop => "var s = String.fromCharCode(256).repeat(65536), f = function (c, i) { if (i === 65535) throw 1; return 0; }; for (;;) { try { Uint16Array.from(s, f); } catch (e) {} }";
    typedarray_new_from_iterator_whose_last_item_is_a_symbol_in_a_loop => "var g = function* () { for (var j = 0; j < 65535; j++) yield 'k' + j; yield Symbol(); }; for (;;) { try { new Uint8Array(g()); } catch (e) {} }";
    typedarray_new_from_iterator_throwing_after_64k_in_a_loop => "var g = function* () { for (var j = 0; j < 65536; j++) yield 'k' + j; throw 1; }; for (;;) { try { new Uint8Array(g()); } catch (e) {} }";
}

// Tiny sources in a loop: a charge for work not done would show as a tick that costs too little fuel (ADR-0182 D3's floor).
floor_cases! {
    typedarray_new_from_tiny_arraylike_in_a_loop => "var o = { length: 4 }; for (;;) { new Uint8Array(o); }";
    typedarray_new_from_tiny_typedarray_conversion_in_a_loop => "var u = new Uint8Array(4); for (;;) { new Float64Array(u); }";
    typedarray_from_tiny_arraylike_in_a_loop => "var o = { length: 4 }; for (;;) { Uint8Array.from(o); }";
    typedarray_from_tiny_typedarray_in_a_loop => "var u = new Uint8Array(4); for (;;) { Uint8Array.from(u); }";
}

// A deadline in the clock import ends each constructor from an array-like or another element type, and TypedArray.from.
deadline_cases! {
    deadline_ends_typedarray_new_from_arraylike => "new Uint8Array({ length: 4 << 20 });";
    deadline_ends_typedarray_new_from_arraylike_wide => "new Float64Array({ length: 1 << 20 });";
    deadline_ends_typedarray_new_from_holey_array_without_iterator => "var a = new Array(1 << 21); a[Symbol.iterator] = undefined; new Uint8Array(a);";
    deadline_ends_typedarray_new_from_typedarray_conversion => "var u = new Uint8Array(2 << 20); new Float64Array(u);";
    deadline_ends_typedarray_new_from_typedarray_bigint_conversion => "var b = new BigInt64Array(1 << 20); new BigUint64Array(b);";
    deadline_ends_typedarray_from_arraylike => "Uint8Array.from({ length: 4 << 20 });";
    deadline_ends_typedarray_from_holey_array => "var a = new Array(1 << 21); a[Symbol.iterator] = undefined; Uint8Array.from(a);";
}

// The same under an interrupt-tick cap, with the hooks of the interrupt error shrinking or detaching the source: the
// construction ends with cpu-budget and no hook callback runs in the middle of it.
reentrancy_cases! {
    reentrancy_typedarray_new_from_arraylike => "{ length: 1 << 20 }", "v.length = 0", "new Uint8Array(v)";
    reentrancy_typedarray_new_from_typedarray => "new Uint8Array(1 << 19)", "v.buffer.transfer()", "new Float64Array(v)";
    reentrancy_typedarray_from_arraylike => "{ length: 1 << 20 }", "v.length = 0", "Uint8Array.from(v)";
    reentrancy_typedarray_from_typedarray => "new Uint8Array(1 << 19)", "v.buffer.transfer()", "Uint8Array.from(v)";
}

/// Runs the body of an invoke and returns what it answered. Every body ends in a string, 'ok:...' for a value and
/// 'threw:Name' for an error, so a crash, a trap or a corrupted result shows as neither.
fn script_answer(name: &str, body: &str) -> String {
    let Some(sh) = shared() else { return String::new() };
    let r =
        run(sh, &format!("function invoke(i){{ try {{ {body} }} catch (e) {{ return 'threw:' + e.name; }} }}"), None);
    assert!(
        matches!(&r.outcome, Outcome::Other(s) if s.starts_with("returned Result(Ok(")),
        "{name}: the call did not return a value: {}",
        r.answer
    );
    // The answer's Debug form lists the returned string as bytes.
    r.answer.split("U8(").skip(1).filter_map(|s| s.split(')').next()?.parse::<u8>().ok()).map(char::from).collect()
}

fn assert_one_of(name: &str, answer: &str, accepted: &[&str]) {
    // script_answer answers an empty string only when there is no runner to run on.
    if shared().is_none() {
        return;
    }
    assert!(!answer.is_empty(), "{name}: the script answered nothing");
    assert!(accepted.iter().any(|a| answer.contains(a)), "{name}: expected one of {accepted:?}, got: {answer}");
}

// Script that runs while a constructor reads its source (a getter, a valueOf, a proxy trap) may delete elements, set
// length and throw. The answer stays the one the element reads give, whatever the patch does with polls: these cells
// hold before and after it.
fn typedarray_from_arraylike_whose_getter_shrinks_it_mid_read() {
    let body = "var o = { length: 8 }; for (var k = 0; k < 8; k++) { (function (k) { Object.defineProperty(o, k, { get: function () { if (k === 2) { delete o[5]; o.length = 0; } return k + 1; }, configurable: true }); })(k); } return 'ok:' + Array.from(new Uint8Array(o)).join();";
    let a = script_answer("getter shrinks the array-like", body);
    assert_one_of("getter shrinks the array-like", &a, &["ok:1,2,3,4,5,0,7,8"]);
}

fn typedarray_from_arraylike_whose_valueof_throws_mid_read() {
    let body = "var o = { length: 100 }; for (var k = 0; k < 100; k++) o[k] = k === 60 ? { valueOf: function () { throw new RangeError('stop'); } } : k; new Uint8Array(o); return 'ok:no throw';";
    let a = script_answer("valueOf throws", body);
    assert_one_of("valueOf throws", &a, &["threw:RangeError"]);
}

fn typedarray_from_arraylike_whose_valueof_runs_script_that_rebuilds_the_source() {
    let body = "var o = { length: 70 }, seen = 0; for (var k = 0; k < 70; k++) o[k] = { valueOf: function () { seen++; if (k === 10) { o.length = 3; for (var j = 0; j < 70; j++) delete o[j]; new Uint8Array(o); } return 7; } }; var t = new Uint8Array(o); return 'ok:' + t.length + ',' + seen;";
    let a = script_answer("valueOf rebuilds the source", body);
    // The inner construction reads 3 deleted elements (no valueOf), the outer one went on to 70 elements read already.
    assert_one_of("valueOf rebuilds the source", &a, &["ok:70,"]);
}

fn typedarray_from_arraylike_proxy_trap_that_throws_mid_read() {
    let body = "var n = 0, p = new Proxy({ length: 200 }, { get: function (t, k) { if (k === Symbol.iterator) return undefined; if (k === 'length') return 200; if (++n === 100) throw new TypeError('trap'); return 1; } }); new Uint8Array(p); return 'ok:no throw';";
    let a = script_answer("proxy trap throws", body);
    assert_one_of("proxy trap throws", &a, &["threw:TypeError"]);
}

fn typedarray_from_with_a_species_constructor_whose_mapfn_detaches_the_target() {
    // The target is reachable through the constructor, so its buffer is detached under the loop that fills it. A write to a
    // detached typed array is ignored; an engine that throws instead must throw a clean error.
    let body = "var t; function C(n) { t = new Uint8Array(n); return t; } Uint8Array.from.call(C, { length: 100 }, function (v, k) { if (k === 40) t.buffer.transfer(); return 7; }); return 'ok:' + t.length + ',' + t.byteLength;";
    let a = script_answer("mapfn detaches the target", body);
    assert_one_of("mapfn detaches the target", &a, &["ok:0,0", "threw:TypeError"]);
}

fn typedarray_constructor_whose_new_target_prototype_getter_detaches_the_source() {
    // The prototype getter runs before the source is read, so the source is out of bounds by then: a clean TypeError.
    let body = "var u = new Uint8Array(1 << 16); var nt = function () {}; Object.defineProperty(nt, 'prototype', { get: function () { u.buffer.transfer(); return Float64Array.prototype; } }); Reflect.construct(Float64Array, [u], nt); return 'ok:no throw';";
    let a = script_answer("prototype getter detaches the source", body);
    assert_one_of("prototype getter detaches the source", &a, &["threw:TypeError"]);
}

fn typedarray_constructor_whose_new_target_prototype_getter_shrinks_the_source() {
    let body = "var rab = new ArrayBuffer(1 << 16, { maxByteLength: 1 << 17 }), u = new Uint8Array(rab); var nt = function () {}; Object.defineProperty(nt, 'prototype', { get: function () { rab.resize(8); return Float64Array.prototype; } }); var t = Reflect.construct(Float64Array, [u], nt); return 'ok:' + (t.length === 8 || t.length === (1 << 16));";
    let a = script_answer("prototype getter shrinks the source", body);
    assert_one_of("prototype getter shrinks the source", &a, &["ok:true", "threw:RangeError", "threw:TypeError"]);
}

fn typedarray_conversion_between_types_keeps_the_values() {
    let body = "var f = new Float64Array([1.5, -2.5, 300, NaN, 2 ** 40]); var i = new Int32Array(f), c = new Uint8ClampedArray(f), h = new Float16Array(f), b = new BigUint64Array(new BigInt64Array([-1n, 5n])); return 'ok:' + [Array.from(i).join(), Array.from(c).join(), Array.from(h).join(), Array.from(b).join()].join('|');";
    let a = script_answer("conversion values", body);
    assert_one_of(
        "conversion values",
        &a,
        &["ok:1,-2,300,0,0|2,0,255,0,255|1.5,-2.5,300,NaN,Infinity|18446744073709551615,5"],
    );
}

fn typedarray_from_and_constructor_agree_on_array_likes_of_every_length_around_a_chunk() {
    let body = "var out = []; for (var n = 0; n < 70; n += 1) { var o = { length: n }; for (var k = 0; k < n; k++) o[k] = k; var a = new Uint8Array(o), b = Uint8Array.from(o), c = new Float32Array(a); if (a.length !== n || b.length !== n || c.length !== n || a.join() !== b.join() || a.join() !== c.join()) out.push(n); } return 'ok:' + out.length;";
    let a = script_answer("lengths around a chunk", body);
    assert_one_of("lengths around a chunk", &a, &["ok:0"]);
}

// Array with, toSpliced and toSorted copy their source one element at a time: a fast array with a js_dup each, an array-like
// or holey array through the generic property read (300 fuel an index), so a source of 64 Ki indices is a stretch of tens of
// millions of fuel with no clock read. String.raw reads and appends one template string per index.
hot_cases! {
    array_with_arraylike_in_a_loop => "var o = { length: 1 << 16 }; for (;;) { Array.prototype.with.call(o, 0, 1); }";
    array_with_holey_array_in_a_loop => "var a = new Array(1 << 16); for (;;) { a.with(0, 1); }";
    array_with_dense_array_in_a_loop => "var a = new Array(1 << 17).fill(1); for (;;) { a.with(0, 1); }";
    array_to_spliced_arraylike_in_a_loop => "var o = { length: 1 << 16 }; for (;;) { Array.prototype.toSpliced.call(o, 0, 0, 1); }";
    array_to_spliced_arraylike_middle_in_a_loop => "var o = { length: 1 << 16 }; for (;;) { Array.prototype.toSpliced.call(o, 100, 50, 1, 2); }";
    array_to_spliced_holey_array_in_a_loop => "var a = new Array(1 << 16); for (;;) { a.toSpliced(0, 0, 1); }";
    array_to_spliced_dense_array_in_a_loop => "var a = new Array(1 << 17).fill(1); for (;;) { a.toSpliced(0, 0, 1); }";
    array_to_sorted_arraylike_in_a_loop => "var o = { length: 1 << 16 }; for (;;) { Array.prototype.toSorted.call(o); }";
    array_to_sorted_holey_array_in_a_loop => "var a = new Array(1 << 16); for (;;) { a.toSorted(); }";
    array_to_sorted_dense_array_in_a_loop => "var a = new Array(1 << 17).fill(1); for (;;) { a.toSorted(); }";
    string_raw_arraylike_in_a_loop => "var r = { length: 1 << 17 }; for (;;) { String.raw({ raw: r }); }";
    string_raw_array_of_strings_in_a_loop => "var r = new Array(1 << 17).fill('ab'); for (;;) { String.raw({ raw: r }); }";
    string_raw_with_substitutions_in_a_loop => "var a = [{ raw: { length: 60000 } }].concat(new Array(59999).fill('s')); for (;;) { String.raw.apply(null, a); }";
    typedarray_join_in_a_loop => "var u = new Uint8Array(1 << 18); for (;;) { u.join(); }";
    typedarray_join_with_separator_in_a_loop => "var u = new Uint8Array(1 << 18); for (;;) { u.join(', '); }";
    typedarray_join_wide_elements_in_a_loop => "var u = new Float64Array(1 << 17); for (;;) { u.join(); }";
    typedarray_to_locale_string_in_a_loop => "var u = new Uint8Array(1 << 16); for (;;) { u.toLocaleString(); }";
    typedarray_slice_species_of_another_type_in_a_loop => "var u = new Uint8Array(1 << 19); u.constructor = { [Symbol.species]: function (n) { return new Float64Array(n); } }; for (;;) { u.slice(); }";
    typedarray_slice_species_of_a_shorter_view_in_a_loop => "var u = new Uint8Array(1 << 19); u.constructor = { [Symbol.species]: function (n) { return new Uint8Array(n); } }; for (;;) { u.slice(); }";
}

// A loop of 31 stays under one chunk of 32 and a loop of 33 polls once inside the call: the 33 stays a control, the 31 is
// charged only by the debit after the loop.
hot_cases! {
    array_with_31_element_arraylike_in_a_loop => "var a = { length: 31 }; for (;;) { Array.prototype.with.call(a, 0, 1); }";
    control_array_with_33_element_arraylike_in_a_loop => "var a = { length: 33 }; for (;;) { Array.prototype.with.call(a, 0, 1); }";
    array_to_spliced_31_element_arraylike_in_a_loop => "var a = { length: 31 }; for (;;) { Array.prototype.toSpliced.call(a, 0, 0, 1); }";
    control_array_to_spliced_33_element_arraylike_in_a_loop => "var a = { length: 33 }; for (;;) { Array.prototype.toSpliced.call(a, 0, 0, 1); }";
    array_to_sorted_31_element_arraylike_in_a_loop => "var a = { length: 31 }; for (;;) { Array.prototype.toSorted.call(a); }";
    control_array_to_sorted_33_element_arraylike_in_a_loop => "var a = { length: 33 }; for (;;) { Array.prototype.toSorted.call(a); }";
    string_raw_31_element_arraylike_in_a_loop => "var a = { raw: { length: 31 } }; for (;;) { String.raw(a); }";
    control_string_raw_33_element_arraylike_in_a_loop => "var a = { raw: { length: 33 } }; for (;;) { String.raw(a); }";
    typedarray_join_31_elements_in_a_loop => "var u = new Uint8Array(31); for (;;) { u.join(); }";
    control_typedarray_join_33_elements_in_a_loop => "var u = new Uint8Array(33); for (;;) { u.join(); }";
    typedarray_slice_species_31_elements_in_a_loop => "var u = new Uint8Array(31); u.constructor = { [Symbol.species]: function (n) { return new Float64Array(n); } }; for (;;) { u.slice(); }";
    control_typedarray_slice_species_33_elements_in_a_loop => "var u = new Uint8Array(33); u.constructor = { [Symbol.species]: function (n) { return new Float64Array(n); } }; for (;;) { u.slice(); }";
    json_stringify_31_property_object_in_a_loop => "var o = {}; for (var k = 0; k < 31; k++) o['k' + k] = 1; for (;;) { JSON.stringify(o); }";
    control_json_stringify_33_property_object_in_a_loop => "var o = {}; for (var k = 0; k < 33; k++) o['k' + k] = 1; for (;;) { JSON.stringify(o); }";
}

// Tiny sources in a loop: a charge for work not done would show as a tick that costs too little fuel (ADR-0182 D3's floor).
floor_cases! {
    array_with_tiny_in_a_loop => "var a = [1, 2, 3, 4]; for (;;) { a.with(0, 1); }";
    array_to_spliced_tiny_in_a_loop => "var a = [1, 2, 3, 4]; for (;;) { a.toSpliced(0, 1); }";
    array_to_sorted_tiny_in_a_loop => "var a = [3, 1, 2, 4]; for (;;) { a.toSorted(); }";
    array_with_tiny_arraylike_in_a_loop => "var o = { length: 4 }; for (;;) { Array.prototype.with.call(o, 0, 1); }";
    string_raw_tiny_in_a_loop => "var t = { raw: ['a', 'b', 'c'] }; for (;;) { String.raw(t, 1, 2); }";
    typedarray_join_tiny_in_a_loop => "var u = new Uint8Array(4); for (;;) { u.join(); }";
    typedarray_slice_species_tiny_in_a_loop => "var u = new Uint8Array(4); u.constructor = { [Symbol.species]: function (n) { return new Float64Array(n); } }; for (;;) { u.slice(); }";
}

// The call's own allocation (a JSON string, a typed array) is over the ceiling before the site is called: the floor is what a
// charge at the site could break.
floor_only_cases! {
    json_stringify_tiny_object_in_a_loop => "var o = { a: 1, b: 2 }; for (;;) { JSON.stringify(o); }";
    json_stringify_tiny_object_with_replacer_array_in_a_loop => "var o = { a: 1, b: 2, c: 3 }, k = ['a', 'c']; for (;;) { JSON.stringify(o, k); }";
}

/// A deadline cell whose operands are built before the marker: the build is interpreted code, and its own clock reads
/// would otherwise end the call before the builtin starts.
fn deadline_after_setup(name: &str, setup: &str, body: &str) {
    let Some(sh) = shared() else { return };
    let r = run(sh, &format!("function invoke(i){{ {WARMUP}{setup} log('hot'); {body} }}"), Some(DEADLINE_READS));
    assert!(r.marker.is_some(), "{name}: the log('hot') marker never fired ({})", r.outcome);
    assert!(
        matches!(r.outcome, Outcome::Deadline),
        "{name}: the clock import's error must end the call within {DEADLINE_READS} reads of the builtin starting, got: {} ({} reads, {} after the marker)",
        r.outcome,
        r.reads.len(),
        r.reads.len() - r.marker.unwrap_or(0)
    );
}

macro_rules! deadline_setup_cases {
    ($($name:ident => $setup:expr, $body:expr;)*) => {$(
        fn $name() { deadline_after_setup(stringify!($name), $setup, $body); }
    )*};
}

// A deadline in the clock import ends each loop.
deadline_cases! {
    deadline_ends_array_with_arraylike => "Array.prototype.with.call({ length: 1 << 20 }, 0, 1);";
    deadline_ends_array_to_spliced_arraylike => "Array.prototype.toSpliced.call({ length: 1 << 20 }, 0, 0, 1);";
    deadline_ends_array_to_sorted_arraylike => "Array.prototype.toSorted.call({ length: 1 << 20 });";
    deadline_ends_string_raw_arraylike => "String.raw({ raw: { length: 1 << 20 } });";
    deadline_ends_typedarray_join => "new Uint8Array(1 << 21).join();";
    deadline_ends_typedarray_join_wide_elements => "new Float64Array(1 << 19).join();";
    deadline_ends_typedarray_slice_species_of_another_type => "var u = new Uint8Array(1 << 20); u.constructor = { [Symbol.species]: function (n) { return new Float64Array(n); } }; u.slice();";
}

deadline_setup_cases! {
    deadline_ends_array_with_dense_array => "var a = new Array(1 << 19).fill(1);", "a.with(0, 1);";
    deadline_ends_json_stringify_100k_properties => "var o = {}; for (var k = 0; k < 100000; k++) o['k' + k] = 1;", "JSON.stringify(o);";
    deadline_ends_object_keys_integer_keys => "var o = {}; for (var k = 0; k < 400000; k++) o[k] = 1;", "Object.keys(o);";
    deadline_ends_for_in_integer_keys => "var o = {}; for (var k = 0; k < 400000; k++) o[k] = 1;", "for (var q in o) {}";
    deadline_ends_json_stringify_integer_keys => "var o = {}; for (var k = 0; k < 400000; k++) o[k] = 1;", "JSON.stringify(o);";
    deadline_ends_typedarray_join_wide_separator => "var u = new Uint8Array(1 << 12), s = String.fromCharCode(256).repeat(1 << 12);", "u.join(s);";
    deadline_ends_json_stringify_replacer_array => "var o = {}, ks = []; for (var k = 0; k < 32768; k++) { o['k' + k] = 1; ks.push('k' + k); }", "JSON.stringify(o, ks);";
    deadline_ends_json_stringify_getters => "var o = {}, g = function () { return 1; }; for (var k = 0; k < 50000; k++) Object.defineProperty(o, 'k' + k, { get: g, enumerable: true });", "JSON.stringify(o);";
}

// The interrupt error's hooks shrink or detach the source mid-loop: the call ends with cpu-budget and no callback runs.
reentrancy_cases! {
    reentrancy_array_with_arraylike => "{ length: 1 << 16 }", "v.length = 0", "Array.prototype.with.call(v, 0, 1)";
    reentrancy_array_to_spliced_arraylike => "{ length: 1 << 16 }", "v.length = 0", "Array.prototype.toSpliced.call(v, 0, 0, 1)";
    reentrancy_array_to_sorted_arraylike => "{ length: 1 << 16 }", "v.length = 0", "Array.prototype.toSorted.call(v)";
    reentrancy_string_raw => "{ length: 1 << 16 }", "v.length = 0", "String.raw({ raw: v })";
    reentrancy_typedarray_join => "new Uint8Array(1 << 19)", "v.buffer.transfer()", "v.join()";
    reentrancy_typedarray_join_wide => "new Float64Array(1 << 18)", "v.buffer.transfer()", "v.join()";
    reentrancy_typedarray_slice_species => "new Uint8Array(1 << 19)", "v.buffer.transfer()", "v.constructor = { [Symbol.species]: function (n) { return new Float64Array(n); } }; v.slice()";
}

reentrancy_cases_at! {
    reentrancy_array_with_dense => dense!("19"), "v.length = 0", "v.with(0, 1)", DENSE_TICKS;
    reentrancy_array_to_spliced_dense => dense!("19"), "v.length = 0", "v.toSpliced(0, 0, 1)", DENSE_TICKS;
    reentrancy_array_to_sorted_dense => dense!("19"), "v.length = 0", "v.toSorted()", DENSE_TICKS;
    reentrancy_json_stringify_properties => JSON_VICTIM, "delete v.k5; v.k70000 = 2", "JSON.stringify(v)", JSON_TICKS;
    reentrancy_json_stringify_replacer_array => JSON_VICTIM, "delete v.k5", "JSON.stringify(v, Object.keys(v))", JSON_TICKS;
}

/// An object of 100,000 properties, built by an interpreted loop: it takes about 25 ticks, so the JSON cells run under a cap
/// above that and their stringify (well over a hundred ticks) must take the call past it.
const JSON_VICTIM: &str = "(function () { var o = {}; for (var k = 0; k < 100000; k++) o['k' + k] = 1; return o; })()";
const JSON_TICKS: u32 = 60;

/// The victims of the cells above, built by code their cap does not trip in: a cell that ended in its own setup would
/// answer cpu-budget without reaching the builtin it is about.
fn the_array_string_join_and_json_victims_finish_under_their_tick_caps() {
    let Some(sh) = shared() else { return };
    for (name, build, ticks) in [
        ("array-like of 64 Ki", "{ length: 1 << 16 }", 3),
        ("2**19 typed array", "new Uint8Array(1 << 19)", 3),
        ("2**18 wide typed array", "new Float64Array(1 << 18)", 3),
        ("dense array", dense!("19"), DENSE_TICKS),
        ("100k property object", JSON_VICTIM, JSON_TICKS),
    ] {
        let r =
            run_with_ticks(sh, &format!("var v = {build}; function invoke(i){{ return 'done'; }}"), None, Some(ticks));
        assert!(builder_ok(&r), "the {name} victim does not finish under the {ticks}-tick cap: {}", r.answer);
    }
}

// Script that runs while a loop reads its source (a getter, a valueOf, a replacer, a proxy trap) may delete elements, set
// length and throw. The answer stays the one the reads give, whatever the patch does with polls: these cells hold before
// and after it.
fn array_with_arraylike_whose_getter_deletes_a_later_element() {
    let body = "var o = { length: 8 }; for (var k = 0; k < 8; k++) { (function (k) { Object.defineProperty(o, k, { get: function () { if (k === 2) { delete o[5]; o.length = 0; } return k + 1; }, configurable: true }); })(k); } return 'ok:' + Array.prototype.with.call(o, 1, 99).join();";
    let a = script_answer("with: getter deletes a later element", body);
    assert_one_of("with: getter deletes a later element", &a, &["ok:1,99,3,4,5,,7,8"]);
}

fn array_to_spliced_arraylike_whose_getter_deletes_a_later_element() {
    let body = "var o = { length: 8 }; for (var k = 0; k < 8; k++) { (function (k) { Object.defineProperty(o, k, { get: function () { if (k === 2) { delete o[5]; o.length = 0; } return k + 1; }, configurable: true }); })(k); } return 'ok:' + Array.prototype.toSpliced.call(o, 1, 1, 'x').join();";
    let a = script_answer("toSpliced: getter deletes a later element", body);
    assert_one_of("toSpliced: getter deletes a later element", &a, &["ok:1,x,3,4,5,,7,8"]);
}

fn array_to_sorted_arraylike_whose_getter_throws_mid_read() {
    let body = "var o = { length: 100 }; for (var k = 0; k < 100; k++) { (function (k) { Object.defineProperty(o, k, { get: function () { if (k === 60) throw new RangeError('stop'); return k; } }); })(k); } Array.prototype.toSorted.call(o); return 'ok:no throw';";
    let a = script_answer("toSorted: getter throws", body);
    assert_one_of("toSorted: getter throws", &a, &["threw:RangeError"]);
}

fn array_with_and_to_spliced_proxy_trap_that_throws_mid_read() {
    for op in [
        "Array.prototype.with.call(p, 0, 1)",
        "Array.prototype.toSpliced.call(p, 0, 0, 1)",
        "Array.prototype.toSorted.call(p)",
    ] {
        let body = format!("var n = 0, p = new Proxy({{ length: 200 }}, {{ has: function () {{ return true; }}, get: function (t, k) {{ if (k === 'length') return 200; if (++n === 100) throw new TypeError('trap'); return 1; }} }}); {op}; return 'ok:no throw';");
        let a = script_answer(op, &body);
        assert_one_of(op, &a, &["threw:TypeError"]);
    }
}

fn array_to_sorted_whose_comparator_empties_the_source_keeps_the_copy() {
    let body = "var a = []; for (var k = 0; k < 100; k++) a.push((k * 37) % 101); var r = a.toSorted(function (x, y) { a.length = 0; return x - y; }); return 'ok:' + r.length + ',' + a.length + ',' + (r[0] === 0 && r[99] === 100);";
    let a = script_answer("toSorted: comparator empties the source", body);
    assert_one_of("toSorted: comparator empties the source", &a, &["ok:100,0,true"]);
}

fn array_copies_agree_with_the_in_place_forms_for_every_length_around_a_chunk() {
    // The reference is Array.from + the in-place operation; the array-like and the holey array go through the generic read.
    let body = "var bad = []; for (var n = 0; n < 70; n++) { var o = { length: n }, h = new Array(n), d = []; for (var k = 0; k < n; k++) { o[k] = (k * 7) % 11; h[k] = (k * 7) % 11; d.push((k * 7) % 11); } for (var src of [o, h, d]) { var ref = Array.from(src); var w = ref.slice(), s = ref.slice(), t = ref.slice().sort(); if (n > 0) w[n - 1] = 'w'; s.splice(1, 2, 'a', 'b', 'c'); var A = Array.prototype; if (n > 0 && A.with.call(src, n - 1, 'w') + '' !== w + '') bad.push('with' + n); if (A.toSpliced.call(src, 1, 2, 'a', 'b', 'c') + '' !== s + '') bad.push('spliced' + n); if (A.toSorted.call(src) + '' !== t + '') bad.push('sorted' + n); } } return 'ok:' + bad.join();";
    let a = script_answer("copies around a chunk", body);
    assert_one_of("copies around a chunk", &a, &["ok:"]);
    if !a.is_empty() {
        assert_eq!(a, "ok:", "a copy differs from its in-place form for these lengths");
    }
}

fn array_with_out_of_range_index_throws_before_reading() {
    let body = "var n = 0, o = { length: 8, get 0() { n++; return 1; } }; try { Array.prototype.with.call(o, 8, 1); } catch (e) { return 'ok:' + e.name + ',' + n; } return 'ok:no throw';";
    let a = script_answer("with: out of range", body);
    assert_one_of("with: out of range", &a, &["ok:RangeError,0"]);
}

fn string_raw_whose_raw_element_getter_deletes_a_later_one() {
    let body = "var o = { length: 8 }; for (var k = 0; k < 8; k++) { (function (k) { Object.defineProperty(o, k, { get: function () { if (k === 2) { delete o[5]; o.length = 0; } return k + 1; }, configurable: true }); })(k); } return 'ok:' + String.raw({ raw: o }, 'a', 'b', 'c', 'd', 'e', 'f', 'g');";
    let a = script_answer("String.raw: element deleted mid-read", body);
    assert_one_of("String.raw: element deleted mid-read", &a, &["ok:1a2b3c4d5eundefinedf7g8"]);
}

fn string_raw_whose_element_conversion_throws_mid_read() {
    let body = "var o = { length: 100 }; for (var k = 0; k < 100; k++) o[k] = k === 60 ? { toString: function () { throw new RangeError('stop'); } } : 'x'; String.raw({ raw: o }); return 'ok:no throw';";
    let a = script_answer("String.raw: toString throws", body);
    assert_one_of("String.raw: toString throws", &a, &["threw:RangeError"]);
}

fn string_raw_whose_substitution_conversion_throws_mid_read() {
    let body = "var o = { length: 100 }, s = []; for (var k = 0; k < 100; k++) { o[k] = 'x'; s.push(k === 70 ? { toString: function () { throw new TypeError('stop'); } } : 'y'); } String.raw.apply(null, [{ raw: o }].concat(s)); return 'ok:no throw';";
    let a = script_answer("String.raw: substitution throws", body);
    assert_one_of("String.raw: substitution throws", &a, &["threw:TypeError"]);
}

fn string_raw_agrees_with_a_manual_build_for_every_length_around_a_chunk() {
    let body = "var bad = []; for (var n = 0; n < 70; n++) { var o = { length: n }, subs = [], want = ''; for (var k = 0; k < n; k++) { o[k] = k % 3 ? 'r' + k : { toString: function () { return 'T'; } }; subs.push('s' + k); } for (var i = 0; i < n; i++) { want += String(o[i]); if (i < n - 1 && i < subs.length) want += subs[i]; } if (String.raw.apply(null, [{ raw: o }].concat(subs)) !== want) bad.push(n); } return 'ok:' + bad.join();";
    let a = script_answer("String.raw around a chunk", body);
    assert_one_of("String.raw around a chunk", &a, &["ok:"]);
    if !a.is_empty() {
        assert_eq!(a, "ok:", "String.raw differs from a manual build for these lengths");
    }
}

fn typedarray_join_whose_separator_detaches_the_buffer() {
    // ToString(separator) runs script before the loop: the loop reads no element and adds the separators of the old length.
    let body = "var u = new Uint8Array(1 << 16); var r = u.join({ toString: function () { u.buffer.transfer(); return '-'; } }); return 'ok:' + r.length + ',' + (r.indexOf('0') < 0);";
    let a = script_answer("join: separator detaches", body);
    assert_one_of("join: separator detaches", &a, &["ok:65535,true"]);
}

fn typedarray_join_whose_separator_shrinks_the_buffer() {
    let body = "var rab = new ArrayBuffer(1 << 16, { maxByteLength: 1 << 17 }), u = new Uint8Array(rab); var r = u.join({ toString: function () { rab.resize(8); return '-'; } }); return 'ok:' + r.length + ',' + r.slice(0, 15);";
    let a = script_answer("join: separator shrinks", body);
    assert_one_of("join: separator shrinks", &a, &["ok:65543,0-0-0-0-0-0-0-0"]);
}

fn typedarray_to_locale_string_whose_element_method_detaches_the_buffer() {
    let body = "var u = new Uint8Array(100), old = Number.prototype.toLocaleString; Number.prototype.toLocaleString = function () { u.buffer.transfer(); return 'x'; }; var r; try { r = u.toLocaleString(); } finally { Number.prototype.toLocaleString = old; } return 'ok:' + r.length + ',' + r[0];";
    let a = script_answer("toLocaleString: element method detaches", body);
    assert_one_of("toLocaleString: element method detaches", &a, &["ok:100,x", "threw:TypeError"]);
}

fn typedarray_join_and_slice_agree_with_a_manual_build_for_every_length_around_a_chunk() {
    let body = "var bad = []; for (var n = 0; n < 70; n++) { var u = new Uint8Array(n), f = new Float32Array(n), want = [], wantf = []; for (var k = 0; k < n; k++) { u[k] = k * 5; f[k] = k + 0.5; want.push(k * 5 & 255); wantf.push(k + 0.5); } if (u.join() !== want.join(',') || u.join('--') !== want.join('--') || f.join(' ') !== wantf.join(' ')) bad.push('join' + n); u.constructor = { [Symbol.species]: function (m) { return new Float64Array(m); } }; var s = u.slice(); if (!(s instanceof Float64Array) || s.length !== n || Array.from(s).join() !== want.join(',')) bad.push('slice' + n); var s2 = u.slice(1, n - 1 < 1 ? 1 : n - 1); if (s2.length !== Math.max(0, n - 2) && n > 1) bad.push('slice2-' + n); } return 'ok:' + bad.join();";
    let a = script_answer("typed array join and slice around a chunk", body);
    assert_one_of("typed array join and slice around a chunk", &a, &["ok:"]);
    if !a.is_empty() {
        assert_eq!(a, "ok:", "a join or slice differs from a manual build for these lengths");
    }
}

fn typedarray_slice_species_that_detaches_the_source_mid_construction() {
    let body = "var u = new Uint8Array(1 << 16); u.constructor = { [Symbol.species]: function (n) { u.buffer.transfer(); return new Float64Array(n); } }; var r = u.slice(); return 'ok:' + r.length;";
    let a = script_answer("slice: species detaches the source", body);
    assert_one_of("slice: species detaches the source", &a, &["threw:TypeError"]);
}

fn json_stringify_whose_to_json_deletes_the_later_properties() {
    let body = "var o = {}; for (var k = 0; k < 100; k++) o['k' + k] = k === 5 ? { toJSON: function () { for (var j = 6; j < 100; j++) delete o['k' + j]; return 't'; } } : k; var r = JSON.parse(JSON.stringify(o)); return 'ok:' + Object.keys(r).length + ',' + r.k5;";
    let a = script_answer("JSON: toJSON deletes later properties", body);
    assert_one_of("JSON: toJSON deletes later properties", &a, &["ok:6,t"]);
}

fn json_stringify_whose_getter_adds_and_deletes_properties_mid_loop() {
    let body = "var o = {}; for (var k = 0; k < 100; k++) o['k' + k] = k; Object.defineProperty(o, 'k3', { get: function () { delete o.k50; o.added = 1; return 'g'; }, enumerable: true, configurable: true }); var r = JSON.parse(JSON.stringify(o)); return 'ok:' + Object.keys(r).length + ',' + r.k3 + ',' + ('added' in r);";
    let a = script_answer("JSON: getter edits the object", body);
    assert_one_of("JSON: getter edits the object", &a, &["ok:99,g,false"]);
}

fn json_stringify_whose_replacer_function_throws_mid_loop() {
    let body = "var o = {}; for (var k = 0; k < 100; k++) o['k' + k] = k; JSON.stringify(o, function (key, v) { if (key === 'k60') throw new RangeError('stop'); return v; }); return 'ok:no throw';";
    let a = script_answer("JSON: replacer throws", body);
    assert_one_of("JSON: replacer throws", &a, &["threw:RangeError"]);
}

fn json_stringify_whose_replacer_array_is_emptied_by_a_getter_mid_read() {
    let body = "var r = []; for (var k = 0; k < 100; k++) r.push('k' + k); Object.defineProperty(r, 50, { get: function () { r.length = 0; return 'k50'; } }); var o = {}; for (var k = 0; k < 100; k++) o['k' + k] = k; var out = JSON.parse(JSON.stringify(o, r)); return 'ok:' + Object.keys(out).length;";
    let a = script_answer("JSON: replacer array emptied", body);
    assert_one_of("JSON: replacer array emptied", &a, &["ok:51"]);
}

fn json_stringify_replacer_array_of_numbers_strings_wrappers_and_duplicates() {
    let body = "var o = {}; for (var k = 0; k < 70; k++) o['k' + k] = k; o[1] = 'one'; var r = ['k1', 1, 'k1', new String('k2'), new Number(7), {}, 'absent', 'k69']; return 'ok:' + JSON.stringify(o, r);";
    let a = script_answer("JSON: replacer array forms", body);
    assert_one_of("JSON: replacer array forms", &a, &["ok:{\"k1\":1,\"1\":\"one\",\"k2\":2,\"k69\":69}"]);
}

fn json_stringify_of_an_object_with_a_proxy_that_throws_in_get() {
    let body = "var n = 0, p = new Proxy({}, { ownKeys: function () { var k = []; for (var i = 0; i < 100; i++) k.push('k' + i); return k; }, getOwnPropertyDescriptor: function () { return { value: 1, enumerable: true, configurable: true }; }, get: function () { if (++n === 70) throw new TypeError('trap'); return 1; } }); JSON.stringify(p); return 'ok:no throw';";
    let a = script_answer("JSON: proxy get throws", body);
    assert_one_of("JSON: proxy get throws", &a, &["threw:TypeError"]);
}

fn json_stringify_agrees_with_a_manual_build_for_every_property_count_around_a_chunk() {
    let body = "var bad = []; for (var n = 0; n < 70; n++) { var o = {}, parts = [], listed = []; for (var k = 0; k < n; k++) { o['p' + k] = k % 2 ? k : 's' + k; parts.push('\"p' + k + '\":' + (k % 2 ? k : '\"s' + k + '\"')); if (k % 3 === 0) listed.push('p' + k); } if (JSON.stringify(o) !== '{' + parts.join(',') + '}') bad.push('all' + n); var want = parts.filter(function (_, k) { return k % 3 === 0; }); if (JSON.stringify(o, listed) !== '{' + want.join(',') + '}') bad.push('list' + n); if (n > 0 && JSON.stringify(o, null, 1) !== '{\\n ' + parts.map(function (p) { return p.replace(':', ': '); }).join(',\\n ') + '\\n}') bad.push('indent' + n); } return 'ok:' + bad.join();";
    let a = script_answer("JSON around a chunk", body);
    assert_one_of("JSON around a chunk", &a, &["ok:"]);
    if !a.is_empty() {
        assert_eq!(a, "ok:", "JSON.stringify differs from a manual build for these property counts");
    }
}

// JSON.parse converts its source to UTF-8 in chunks of 4,096 characters, each charged and polled, so a source of a million
// characters is a few hundred polls, not one stretch of 15 to 70M fuel. The sources are flat strings before the marker, so the
// rope's flatten is not part of the call, and their results are small or cheap to free.
hot_setup_cases! {
    json_parse_text_of_300_long_strings_in_a_loop => r#"var x = 'x'.repeat(4096), p = []; for (var i = 0; i < 300; i++) p.push('"' + x + '"'); var t = '[' + p.join(',') + ']'; t.charCodeAt(0);"#, r#"for (;;) { JSON.parse(t); }"#;
    json_parse_text_of_300_long_wide_strings_in_a_loop => r#"var x = String.fromCharCode(256).repeat(4096), p = []; for (var i = 0; i < 300; i++) p.push('"' + x + '"'); var t = '[' + p.join(',') + ']'; t.charCodeAt(0);"#, r#"for (;;) { JSON.parse(t); }"#;
    json_parse_text_of_300_long_latin1_strings_in_a_loop => r#"var x = String.fromCharCode(233).repeat(4096), p = []; for (var i = 0; i < 300; i++) p.push('"' + x + '"'); var t = '[' + p.join(',') + ']'; t.charCodeAt(0);"#, r#"for (;;) { JSON.parse(t); }"#;
    json_parse_text_of_200k_integer_keys_in_a_loop => r#"var t = '{'; for (var b = 0; b < 2000; b++) { var p = []; for (var j = 0; j < 100; j++) p.push('"' + (b * 100 + j) + '":1'); t += p.join(',') + ','; } t += '"z":1}'; var p = null; t.charCodeAt(0);"#, r#"for (;;) { JSON.parse(t); }"#;
    // A text of about 600k characters converts in one stretch under the ceiling; the pieces a fix cuts the conversion into
    // must not charge it twice.
    control_json_parse_text_of_150_long_strings_in_a_loop => r#"var x = 'x'.repeat(4096), p = []; for (var i = 0; i < 150; i++) p.push('"' + x + '"'); var t = '[' + p.join(',') + ']'; t.charCodeAt(0);"#, r#"for (;;) { JSON.parse(t); }"#;
}

// One string literal is parsed in a single stretch (json_parse_string builds the whole value before returning), so a literal of
// a million characters is one stretch of 30 to 190M fuel whatever the text around it costs. The text is a flat string before the
// marker and the result is one string, so its free is cheap.
hot_setup_cases! {
    json_parse_one_ascii_string_literal_of_1mi_in_a_loop => r#"var t = '"' + 'x'.repeat(1 << 20) + '"'; t.charCodeAt(0);"#, r#"for (;;) { JSON.parse(t); }"#;
    json_parse_one_latin1_string_literal_of_1mi_in_a_loop => r#"var t = '"' + String.fromCharCode(233).repeat(1 << 20) + '"'; t.charCodeAt(0);"#, r#"for (;;) { JSON.parse(t); }"#;
    json_parse_one_wide_string_literal_of_1mi_in_a_loop => r#"var t = '"' + String.fromCharCode(256).repeat(1 << 20) + '"'; t.charCodeAt(0);"#, r#"for (;;) { JSON.parse(t); }"#;
    json_parse_one_string_literal_of_1mi_escapes_in_a_loop => r#"var t = '"' + '\\n'.repeat(1 << 19) + '"'; t.charCodeAt(0);"#, r#"for (;;) { JSON.parse(t); }"#;
    json_parse_one_string_literal_of_1mi_hex_escapes_in_a_loop => r#"var t = '"' + '\\u00e9'.repeat(1 << 17) + '"'; t.charCodeAt(0);"#, r#"for (;;) { JSON.parse(t); }"#;
}

// A literal of 300k characters (about 10M fuel unpolled) is one stretch under the ceiling; the pieces a fix cuts the literal into
// must not charge it twice.
hot_setup_cases! {
    control_json_parse_one_ascii_string_literal_of_300k_in_a_loop => r#"var t = '"' + 'x'.repeat(300000) + '"'; t.charCodeAt(0);"#, r#"for (;;) { JSON.parse(t); }"#;
    control_json_parse_one_wide_string_literal_of_100k_in_a_loop => r#"var t = '"' + String.fromCharCode(256).repeat(100000) + '"'; t.charCodeAt(0);"#, r#"for (;;) { JSON.parse(t); }"#;
}

// 200k string-named properties are about 35 MiB of heap in the runner, over its 24 MiB script cap, so JSON.parse of one ends the
// call with a memory-limit answer (an out-of-memory error is uncatchable, so the script's try does not see it) instead of a long
// stretch; 100k fit.
fn json_parse_of_string_keys_fits_the_script_heap_at_100k_and_not_at_200k() {
    let Some(sh) = shared() else { return };
    for (n, expect) in [(100_000, "ok:parsed"), (200_000, "")] {
        let body = format!(
            "var t = '{{'; for (var b = 0; b < {}; b++) {{ var p = []; for (var j = 0; j < 100; j++) p.push('\"k' + (b * 100 + j) + '\":1'); t += p.join(',') + ','; }} t += '\"z\":1}}'; p = null; t.charCodeAt(0); log('cb'); try {{ JSON.parse(t); return 'ok:parsed'; }} catch (e) {{ return 'threw:' + e.name; }}",
            n / 100
        );
        // Building the 200k-key text costs about 2G fuel, over the default budget.
        let r = run_with_fuel(sh, &format!("function invoke(i){{ {body} }}"), None, None, 6_000_000_000);
        let answer: String = r
            .answer
            .split("U8(")
            .skip(1)
            .filter_map(|s| s.split(')').next()?.parse::<u8>().ok())
            .map(char::from)
            .collect();
        if expect.is_empty() {
            // The refusal is the call's answer, not a value the script returned.
            assert!(
                answer.is_empty() && r.outcome.to_string().contains("memory-limit"),
                "{n} string keys: expected a memory-limit answer, got {answer:?} ({})",
                r.outcome
            );
            // The text was built and the call reached the try, so the out-of-memory is JSON.parse's.
            assert_eq!(r.callbacks, 1, "{n} string keys: the call must reach the parse");
        } else {
            assert!(answer.contains(expect), "{n} string keys: expected {expect}, got {answer:?} ({})", r.outcome);
        }
    }
}

// A text is charged for its own characters at any length: the controls straddle 1,024 characters, where nothing changes.
hot_cases! {
    control_json_parse_text_of_1023_chars_in_a_loop => r#"var t = '[' + '1,'.repeat(510) + '1]'; for (;;) { JSON.parse(t); }"#;
    control_json_parse_text_of_1025_chars_in_a_loop => r#"var t = '[' + '1,'.repeat(511) + '1]'; for (;;) { JSON.parse(t); }"#;
}

// The reviver walk (internalize_json_property) calls the reviver for every value, with a fresh context object and an atom per
// index or name: about 5k fuel a value, charged and polled at each value, so a walk of any length is cut into polls.
hot_setup_cases! {
    json_parse_reviver_over_array_of_5k_in_a_loop => r#"var t = '[' + '1,'.repeat(4999) + '1]', rv = function (k, v) { return v; };"#, r#"for (;;) { JSON.parse(t, rv); }"#;
    json_parse_reviver_over_array_of_50k_in_a_loop => r#"var t = '[' + '1,'.repeat(49999) + '1]', rv = function (k, v) { return v; };"#, r#"for (;;) { JSON.parse(t, rv); }"#;
    json_parse_reviver_over_object_of_5k_properties_in_a_loop => r#"var p = []; for (var i = 0; i < 5000; i++) p.push('"k' + i + '":1'); var t = '{' + p.join(',') + '}', rv = function (k, v) { return v; }; t.charCodeAt(0);"#, r#"for (;;) { JSON.parse(t, rv); }"#;
    json_parse_reviver_over_object_of_5k_integer_keys_in_a_loop => r#"var p = []; for (var i = 0; i < 5000; i++) p.push('"' + i + '":1'); var t = '{' + p.join(',') + '}', rv = function (k, v) { return v; }; t.charCodeAt(0);"#, r#"for (;;) { JSON.parse(t, rv); }"#;
    json_parse_reviver_that_deletes_over_array_of_5k_in_a_loop => r#"var t = '[' + '1,'.repeat(4999) + '1]', rv = function (k, v) { return k === '' ? v : undefined; };"#, r#"for (;;) { JSON.parse(t, rv); }"#;
    json_parse_reviver_over_nested_arrays_in_a_loop => r#"var t = '[' + '[1,2],'.repeat(1999) + '[1,2]]', rv = function (k, v) { return v; };"#, r#"for (;;) { JSON.parse(t, rv); }"#;
}

// A walk of 31 values and one of 33 are both charged at each value, so neither length needs a debit of its own.
hot_setup_cases! {
    json_parse_reviver_over_31_element_array_in_a_loop => r#"var t = '[' + '1,'.repeat(30) + '1]', rv = function (k, v) { return v; };"#, r#"for (;;) { JSON.parse(t, rv); }"#;
    control_json_parse_reviver_over_33_element_array_in_a_loop => r#"var t = '[' + '1,'.repeat(32) + '1]', rv = function (k, v) { return v; };"#, r#"for (;;) { JSON.parse(t, rv); }"#;
}

// A tiny source with a reviver: a charge for work not done would show as a tick that costs too little fuel (ADR-0182 D3's floor).
floor_cases! {
    json_parse_reviver_tiny_in_a_loop => r#"var rv = function (k, v) { return v; }; for (;;) { JSON.parse('[1]', rv); }"#;
    json_parse_reviver_tiny_object_in_a_loop => r#"var rv = function (k, v) { return v; }; for (;;) { JSON.parse('{"a":1}', rv); }"#;
}

// A Proxy's own-key list is read through its ownKeys trap, then each key's descriptor through getOwnPropertyDescriptor for
// the readers that keep enumerable names only: one call into script from C per key, about 5k fuel each, with no poll between
// them (Reflect.ownKeys makes no such call and stays under the ceiling). The group is named so it can be dropped as one.
hot_setup_cases! {
    proxy_own_keys_object_keys_with_descriptor_trap_in_a_loop => r#"var ks = []; for (var i = 0; i < 5000; i++) ks.push('k' + i); var px = new Proxy({}, { ownKeys: function () { return ks; }, getOwnPropertyDescriptor: function () { return { value: 1, enumerable: true, configurable: true }; } });"#, r#"for (;;) { Object.keys(px); }"#;
    proxy_own_keys_json_stringify_with_descriptor_trap_in_a_loop => r#"var ks = []; for (var i = 0; i < 5000; i++) ks.push('k' + i); var px = new Proxy({}, { ownKeys: function () { return ks; }, getOwnPropertyDescriptor: function () { return { value: 1, enumerable: true, configurable: true }; } });"#, r#"for (;;) { JSON.stringify(px); }"#;
    proxy_own_keys_object_entries_with_descriptor_trap_in_a_loop => r#"var ks = []; for (var i = 0; i < 3000; i++) ks.push('k' + i); var px = new Proxy({}, { ownKeys: function () { return ks; }, getOwnPropertyDescriptor: function () { return { value: 1, enumerable: true, configurable: true }; } });"#, r#"for (;;) { Object.entries(px); }"#;
    proxy_own_keys_for_in_with_descriptor_trap_in_a_loop => r#"var ks = []; for (var i = 0; i < 5000; i++) ks.push('k' + i); var px = new Proxy({}, { ownKeys: function () { return ks; }, getOwnPropertyDescriptor: function () { return { value: 1, enumerable: true, configurable: true }; } });"#, r#"for (;;) { for (var q in px) {} }"#;
    control_proxy_own_keys_reflect_own_keys_in_a_loop => r#"var ks = []; for (var i = 0; i < 5000; i++) ks.push('k' + i); var px = new Proxy({}, { ownKeys: function () { return ks; }, getOwnPropertyDescriptor: function () { return { value: 1, enumerable: true, configurable: true }; } });"#, r#"for (;;) { Reflect.ownKeys(px); }"#;
}

// What the walk and the key reads answer does not depend on where they are polled: a reviver that throws, deletes the
// holder's other members or shortens it mid-walk, and a trap that throws or reports fewer keys on a later call.
fn json_parse_reviver_that_throws_mid_walk() {
    let body = r#"var n = 0, t = '[' + '1,'.repeat(299) + '1]'; JSON.parse(t, function (k, v) { if (++n === 200) throw new RangeError('stop'); return v; }); return 'ok:no throw';"#;
    let a = script_answer("reviver throws", body);
    assert_one_of("reviver throws", &a, &["threw:RangeError"]);
}

fn json_parse_reviver_that_shortens_the_array_it_walks() {
    let body = r#"var t = '[' + '1,'.repeat(99) + '1]', seen = 0; var r = JSON.parse(t, function (k, v) { if (k === '10') this.length = 5; if (k !== '') seen++; return v; }); return 'ok:' + r.length + ',' + seen;"#;
    let a = script_answer("reviver shortens the array", body);
    assert_one_of("reviver shortens the array", &a, &["ok:11,100"]);
}

fn json_parse_reviver_that_deletes_the_members_not_yet_walked() {
    let body = r#"var p = []; for (var i = 0; i < 100; i++) p.push('"k' + i + '":' + i); var seen = []; var r = JSON.parse('{' + p.join(',') + '}', function (k, v) { if (k === 'k3') { for (var j = 4; j < 100; j++) delete this['k' + j]; } if (k !== '') seen.push(k); return v; }); return 'ok:' + Object.keys(r).length + ',' + seen.length;"#;
    let a = script_answer("reviver deletes the rest", body);
    assert_one_of("reviver deletes the rest", &a, &["ok:4,100"]);
}

fn json_parse_reviver_over_a_large_array_returns_what_it_is_given_and_what_it_replaces() {
    let body = r#"var t = '[' + '1,'.repeat(9999) + '1]'; var a = JSON.parse(t, function (k, v) { return k === '' ? v : v + 1; }); var b = JSON.parse(t, function (k, v) { return k === '' || Number(k) % 2 ? v : undefined; }); var c = 0; for (var i = 0; i < a.length; i++) c += a[i]; return 'ok:' + a.length + ',' + c + ',' + (b.length) + ',' + (0 in b);"#;
    let a = script_answer("reviver result", body);
    assert_one_of("reviver result", &a, &["ok:10000,20000,10000,false"]);
}

fn json_parse_reviver_over_a_large_object_keeps_the_member_order() {
    let body = r#"var p = []; for (var i = 0; i < 3000; i++) p.push('"k' + i + '":' + i); var order = []; var r = JSON.parse('{' + p.join(',') + '}', function (k, v) { if (k !== '') order.push(k); return k === 'k7' ? undefined : v; }); var bad = 0; for (var i = 0; i < 3000; i++) if (order[i] !== 'k' + i) bad++; return 'ok:' + bad + ',' + order.length + ',' + Object.keys(r).length + ',' + ('k7' in r);"#;
    let a = script_answer("reviver order", body);
    assert_one_of("reviver order", &a, &["ok:0,3000,2999,false"]);
}

fn proxy_own_keys_trap_that_throws_in_the_descriptor_read_mid_list() {
    let body = r#"var n = 0, ks = []; for (var i = 0; i < 300; i++) ks.push('k' + i); var p = new Proxy({}, { ownKeys: function () { return ks; }, getOwnPropertyDescriptor: function () { if (++n === 200) throw new RangeError('stop'); return { value: 1, enumerable: true, configurable: true }; } }); Object.keys(p); return 'ok:no throw';"#;
    let a = script_answer("descriptor trap throws", body);
    assert_one_of("descriptor trap throws", &a, &["threw:RangeError"]);
}

fn proxy_own_keys_list_shortened_by_a_descriptor_trap_mid_list() {
    let body = r#"var ks = []; for (var i = 0; i < 300; i++) ks.push('k' + i); var p = new Proxy({}, { ownKeys: function () { return ks; }, getOwnPropertyDescriptor: function (t, k) { if (k === 'k10') ks.length = 0; return { value: 1, enumerable: true, configurable: true }; } }); return 'ok:' + Object.keys(p).length;"#;
    let a = script_answer("descriptor trap shortens the list", body);
    assert_one_of("descriptor trap shortens the list", &a, &["ok:300"]);
}

// A Proxy's getOwnPropertyDescriptor trap is called once per name by every builtin that copies or lists its own properties, so each
// loop charges the call and polls (a trap that does nothing costs about 5,600 fuel a name).
hot_setup_cases! {
    proxy_own_keys_object_spread_with_descriptor_trap_in_a_loop => r#"var ks = []; for (var i = 0; i < 5000; i++) ks.push('k' + i); var px = new Proxy({}, { ownKeys: function () { return ks; }, getOwnPropertyDescriptor: function () { return { value: 1, enumerable: true, configurable: true }; } });"#, r#"for (;;) { ({ ...px }); }"#;
    proxy_own_keys_object_rest_with_descriptor_trap_in_a_loop => r#"var ks = []; for (var i = 0; i < 5000; i++) ks.push('k' + i); var px = new Proxy({}, { ownKeys: function () { return ks; }, getOwnPropertyDescriptor: function () { return { value: 1, enumerable: true, configurable: true }; } });"#, r#"for (;;) { var { ...r } = px; }"#;
    proxy_own_keys_object_assign_with_descriptor_trap_in_a_loop => r#"var ks = []; for (var i = 0; i < 5000; i++) ks.push('k' + i); var px = new Proxy({}, { ownKeys: function () { return ks; }, getOwnPropertyDescriptor: function () { return { value: 1, enumerable: true, configurable: true }; } });"#, r#"for (;;) { Object.assign({}, px); }"#;
    proxy_own_keys_get_own_property_descriptors_with_descriptor_trap_in_a_loop => r#"var ks = []; for (var i = 0; i < 2000; i++) ks.push('k' + i); var px = new Proxy({}, { ownKeys: function () { return ks; }, getOwnPropertyDescriptor: function () { return { value: 1, enumerable: true, configurable: true }; } });"#, r#"for (;;) { Object.getOwnPropertyDescriptors(px); }"#;
    proxy_own_keys_is_frozen_with_descriptor_trap_in_a_loop => r#"var t = {}; for (var i = 0; i < 5000; i++) t['k' + i] = 1; Object.freeze(t); var px = new Proxy(t, { getOwnPropertyDescriptor: function () { return { value: 1, writable: false, enumerable: true, configurable: false }; } });"#, r#"for (;;) { Object.isFrozen(px); }"#;
    proxy_own_keys_freeze_with_descriptor_trap_in_a_loop => r#"var t = {}; for (var i = 0; i < 5000; i++) t['k' + i] = 1; Object.freeze(t); var px = new Proxy(t, { getOwnPropertyDescriptor: function () { return { value: 1, writable: false, enumerable: true, configurable: false }; } });"#, r#"for (;;) { Object.freeze(px); }"#;
    proxy_own_keys_object_values_with_descriptor_trap_in_a_loop => r#"var ks = []; for (var i = 0; i < 5000; i++) ks.push('k' + i); var px = new Proxy({}, { ownKeys: function () { return ks; }, getOwnPropertyDescriptor: function () { return { value: 1, enumerable: true, configurable: true }; } });"#, r#"for (;;) { Object.values(px); }"#;
}

// The same loops over a plain object: each name costs the copy, the descriptor object or the redefinition, in a name list as long as the
// object's properties.
hot_setup_cases! {
    object_spread_of_12k_properties_in_a_loop => r#"var o = {}; for (var i = 0; i < 12000; i++) o['k' + i] = i;"#, r#"for (;;) { ({ ...o }); }"#;
    object_assign_of_12k_properties_in_a_loop => r#"var o = {}; for (var i = 0; i < 12000; i++) o['k' + i] = i;"#, r#"for (;;) { Object.assign({}, o); }"#;
    object_get_own_property_descriptors_of_2k_properties_in_a_loop => r#"var o = {}; for (var i = 0; i < 2000; i++) o['k' + i] = i;"#, r#"for (;;) { Object.getOwnPropertyDescriptors(o); }"#;
    object_freeze_of_40k_properties_in_a_loop => r#"var o = {}; for (var i = 0; i < 40000; i++) o['k' + i] = i;"#, r#"for (;;) { Object.freeze(o); }"#;
}

// The lexer's loops run over a text of millions of characters with no value boundary to poll at: runs of whitespace, the digits of
// a number, the characters of an identifier, and the scan for a syntax error's line and column.
hot_setup_cases! {
    json_parse_4mi_of_spaces_in_a_loop => r#"var t = ' '.repeat(1 << 22) + '1'; t.charCodeAt(0);"#, r#"for (;;) { JSON.parse(t); }"#;
    json_parse_4mi_of_newlines_in_a_loop => r#"var t = '\n'.repeat(1 << 22) + '1'; t.charCodeAt(0);"#, r#"for (;;) { JSON.parse(t); }"#;
    json_parse_number_of_1mi_digits_in_a_loop => r#"var t = '1'.repeat(1 << 20); t.charCodeAt(0);"#, r#"for (;;) { JSON.parse(t); }"#;
    json_parse_number_with_1mi_fraction_digits_in_a_loop => r#"var t = '1.' + '1'.repeat(1 << 20); t.charCodeAt(0);"#, r#"for (;;) { JSON.parse(t); }"#;
    json_parse_number_with_1mi_exponent_digits_in_a_loop => r#"var t = '1e' + '1'.repeat(1 << 20); t.charCodeAt(0);"#, r#"for (;;) { JSON.parse(t); }"#;
    json_parse_identifier_of_1mi_characters_in_a_loop => r#"var t = 'a'.repeat(1 << 20); t.charCodeAt(0);"#, r#"for (;;) { try { JSON.parse(t); } catch (e) {} }"#;
    json_parse_number_error_after_4mi_of_newlines_in_a_loop => r#"var t = '\n'.repeat(1 << 22) + '-'; t.charCodeAt(0);"#, r#"for (;;) { try { JSON.parse(t); } catch (e) {} }"#;
    json_parse_number_error_after_4mi_of_spaces_in_a_loop => r#"var t = ' '.repeat(1 << 22) + '-'; t.charCodeAt(0);"#, r#"for (;;) { try { JSON.parse(t); } catch (e) {} }"#;
    json_parse_number_error_after_4mi_of_crlf_in_a_loop => r#"var t = '\r\n'.repeat(1 << 21) + '-'; t.charCodeAt(0);"#, r#"for (;;) { try { JSON.parse(t); } catch (e) {} }"#;
    json_parse_syntax_error_after_4mi_of_newlines_in_a_loop => r#"var t = '\n'.repeat(1 << 22) + 'x'; t.charCodeAt(0);"#, r#"for (;;) { try { JSON.parse(t); } catch (e) {} }"#;
}

// strtod's time follows the digits it reads and the exponent it scales by, not the token's length: a number of 17 digits and an
// exponent of 300 costs 380k fuel, one of 600 digits 1.3M, so a text of many of them runs far past what its bytes are charged.
hot_setup_cases! {
    json_parse_100k_numbers_of_17_digits_and_e300_in_a_loop => r#"var n = '1.2345678901234567e300', t = '[' + Array(100000).fill(n).join(',') + ']'; t.charCodeAt(0);"#, r#"for (;;) { JSON.parse(t); }"#;
    json_parse_100k_numbers_of_e_minus_300_in_a_loop => r#"var t = '[' + Array(100000).fill('1e-300').join(',') + ']'; t.charCodeAt(0);"#, r#"for (;;) { JSON.parse(t); }"#;
    json_parse_100k_numbers_of_e500_in_a_loop => r#"var t = '[' + Array(100000).fill('1e500').join(',') + ']'; t.charCodeAt(0);"#, r#"for (;;) { JSON.parse(t); }"#;
    json_parse_5k_integers_of_600_digits_and_e_minus_100_in_a_loop => r#"var n = '1234567890'.repeat(60) + 'e-100', t = '[' + Array(5000).fill(n).join(',') + ']'; t.charCodeAt(0);"#, r#"for (;;) { JSON.parse(t); }"#;
    json_parse_5k_integers_of_800_digits_and_e_minus_300_in_a_loop => r#"var n = '1234567890'.repeat(80) + 'e-300', t = '[' + Array(5000).fill(n).join(',') + ']'; t.charCodeAt(0);"#, r#"for (;;) { JSON.parse(t); }"#;
    json_parse_5k_integers_of_300_digits_in_a_loop => r#"var n = '1234567890'.repeat(30), t = '[' + Array(5000).fill(n).join(',') + ']'; t.charCodeAt(0);"#, r#"for (;;) { JSON.parse(t); }"#;
    json_parse_3k_integers_of_1100_digits_and_e_minus_900_in_a_loop => r#"var n = '1234567890'.repeat(110) + 'e-900', t = '[' + Array(3000).fill(n).join(',') + ']'; t.charCodeAt(0);"#, r#"for (;;) { JSON.parse(t); }"#;
    json_parse_5k_fractions_of_800_digits_and_e300_in_a_loop => r#"var n = '1.' + '1234567890'.repeat(80) + 'e300', t = '[' + Array(5000).fill(n).join(',') + ']'; t.charCodeAt(0);"#, r#"for (;;) { JSON.parse(t); }"#;
    json_parse_3k_fractions_of_1000_leading_zeros_in_a_loop => r#"var n = '0.' + '0'.repeat(1000) + '1', t = '[' + Array(3000).fill(n).join(',') + ']'; t.charCodeAt(0);"#, r#"for (;;) { JSON.parse(t); }"#;
}

// The parse records a reviver walk builds are freed after the walk, one per value and nested like the value, and a reviver that
// replaces a value leaves the record holding the last reference to the original.
hot_setup_cases! {
    json_parse_reviver_replacing_20k_objects_in_a_loop => r#"var t = '[' + '{"a":1},'.repeat(19999) + '{"a":1}]', rv = function (k, v) { return k === '' ? v : 0; };"#, r#"for (;;) { JSON.parse(t, rv); }"#;
}

// A reviver's hooks, as for every builtin that calls script: the interrupt error runs none, and the call answers cpu-budget.
reentrancy_cases! {
    reentrancy_json_parse_reviver_over_array => r#"(function () { globalThis.rv = function (k, v) { if (k !== '') globalThis.h = this; return v; }; return '[' + '1,'.repeat(1499) + '1]'; })()"#, "h.length = 0", "JSON.parse(v, rv)";
    reentrancy_json_parse_reviver_over_object => r#"(function () { globalThis.rv = function (k, v) { if (k !== '') globalThis.h = this; return v; }; var p = []; for (var i = 0; i < 1000; i++) p.push('"k' + i + '":1'); return '{' + p.join(',') + '}'; })()"#, "for (var q in h) delete h[q]", "JSON.parse(v, rv)";
}

// JSON.stringify's quoting is charged by the character, and a long output is made room for once. The strings are built before the
// marker so the gaps measured are the call's.
hot_setup_cases! {
    json_stringify_1mi_string_in_a_loop =>
        "var s = 'a'.repeat(1 << 20); s.charCodeAt(0);", "for (;;) { JSON.stringify(s); }";
    json_stringify_256ki_quotes_needing_escapes_in_a_loop =>
        "var s = '\"'.repeat(1 << 18); s.charCodeAt(0);", "for (;;) { JSON.stringify(s); }";
    json_stringify_object_with_a_1mi_key_in_a_loop =>
        "var o = {}; o['k'.repeat(1 << 20)] = 1;", "for (;;) { JSON.stringify(o); }";
    json_stringify_string_object_of_1mi_in_a_loop =>
        "var s = new String('a'.repeat(1 << 20));", "for (;;) { JSON.stringify(s); }";
    json_stringify_wide_512ki_string_in_a_loop =>
        "var s = String.fromCharCode(256).repeat(1 << 19); s.charCodeAt(0);", "for (;;) { JSON.stringify(s); }";
    json_stringify_object_of_64_values_of_16ki_in_a_loop =>
        "var o = {}, v = 'a'.repeat(1 << 14); for (var k = 0; k < 64; k++) o['k' + k] = v;", "for (;;) { JSON.stringify(o); }";
    // A character written as \uXXXX goes through snprintf, about 1,900 fuel each.
    json_stringify_64ki_control_characters_in_a_loop =>
        "var s = String.fromCharCode(1).repeat(1 << 16); s.charCodeAt(0);", "for (;;) { JSON.stringify(s); }";
    json_stringify_64ki_lone_surrogates_in_a_loop =>
        "var s = String.fromCharCode(0xd800).repeat(1 << 16); s.charCodeAt(0);", "for (;;) { JSON.stringify(s); }";
    json_stringify_256ki_wide_quotes_in_a_loop =>
        "var s = (String.fromCharCode(256) + String.fromCharCode(34)).repeat(1 << 17); s.charCodeAt(0);", "for (;;) { JSON.stringify(s); }";
    json_stringify_256ki_narrow_then_one_wide_character_in_a_loop =>
        "var s = 'a'.repeat(1 << 18) + String.fromCharCode(256); s.charCodeAt(0);", "for (;;) { JSON.stringify(s); }";
    json_stringify_array_of_four_256ki_strings_and_a_wide_one_in_a_loop =>
        "var s = 'a'.repeat(1 << 18), a = [s, s, s, s, String.fromCharCode(256)]; s.charCodeAt(0);", "for (;;) { JSON.stringify(a); }";
    // Escapes make the output longer than the string: the buffer is made room for by its quoted length, counted and charged first.
    json_stringify_4mi_quotes_in_a_loop =>
        "var s = '\"'.repeat(1 << 22); s.charCodeAt(0);", "for (;;) { JSON.stringify(s); }";
    json_stringify_3mi_text_then_1mi_quotes_in_a_loop =>
        "var s = 'a'.repeat(3 << 20) + '\"'.repeat(1 << 20); s.charCodeAt(0);", "for (;;) { JSON.stringify(s); }";
    json_stringify_1_5mi_control_characters_in_a_loop =>
        "var s = String.fromCharCode(1).repeat(3 << 19); s.charCodeAt(0);", "for (;;) { JSON.stringify(s); }";
    json_stringify_1_5mi_lone_surrogates_in_a_loop =>
        "var s = String.fromCharCode(0xd800).repeat(3 << 19); s.charCodeAt(0);", "for (;;) { JSON.stringify(s); }";
    json_stringify_1_5mi_newlines_in_a_loop =>
        "var s = '\\n'.repeat(3 << 19); s.charCodeAt(0);", "for (;;) { JSON.stringify(s); }";
    json_stringify_1_5mi_wide_quotes_in_a_loop =>
        "var s = (String.fromCharCode(256) + '\"').repeat(3 << 18); s.charCodeAt(0);", "for (;;) { JSON.stringify(s); }";
    // A member's key and value are charged together: its fixed cost is covered once, not once for each.
    json_stringify_5000_members_of_36_character_keys_and_37_character_values_in_a_loop =>
        "var o = {}, v = 'v'.repeat(37); for (var k = 0; k < 5000; k++) o['k' + String(k).padStart(35, '0')] = v;", "for (;;) { JSON.stringify(o); }";
    json_stringify_5000_members_of_36_character_keys_and_37_character_values_with_indent_in_a_loop =>
        "var o = {}, v = 'v'.repeat(37); for (var k = 0; k < 5000; k++) o['k' + String(k).padStart(35, '0')] = v;", "for (;;) { JSON.stringify(o, null, 2); }";
    json_stringify_5000_members_of_16_character_keys_and_37_character_values_in_a_loop =>
        "var o = {}, v = 'v'.repeat(37); for (var k = 0; k < 5000; k++) o['k' + String(k).padStart(15, '0')] = v;", "for (;;) { JSON.stringify(o); }";
    json_stringify_5000_members_of_20_character_keys_and_3_character_values_in_a_loop =>
        "var o = {}; for (var k = 0; k < 5000; k++) o['k' + String(k).padStart(19, '0')] = 'abc';", "for (;;) { JSON.stringify(o); }";
    json_stringify_array_of_5000_strings_of_37_characters_in_a_loop =>
        "var a = []; for (var k = 0; k < 5000; k++) a.push('v'.repeat(37));", "for (;;) { JSON.stringify(a); }";
    json_stringify_37_character_string_in_a_loop =>
        "var s = 'v'.repeat(37);", "for (;;) { JSON.stringify(s); }";
}

// A growing buffer of a few MiB is copied by one realloc, as before the patch (a block held beside it would count against the
// memory limit, ADR-0182 D9): the stretch of restactd#1578, so this cell holds under twice the ceiling.
hot_setup_residual_cases! {
    json_stringify_array_of_four_1mi_strings_in_a_loop =>
        "var s = 'a'.repeat(1 << 20), a = [s, s, s, s]; s.charCodeAt(0);", "for (;;) { JSON.stringify(a); }";
}

// A call on a tiny input is charged for the work it does, never more (ADR-0182 D4), so a loop of them reaches the ceiling
// and does not fall under the D3 floor.
floor_cases! {
    json_stringify_tiny_string_in_a_loop => "for (;;) { JSON.stringify('abc'); }";
    json_stringify_number_in_a_loop => "for (;;) { JSON.stringify(1); }";
    json_stringify_one_member_object_in_a_loop => "var o = { a: 1 }; for (;;) { JSON.stringify(o); }";
    json_stringify_empty_object_in_a_loop => "var o = {}; for (;;) { JSON.stringify(o); }";
    json_stringify_empty_array_in_a_loop => "var o = []; for (;;) { JSON.stringify(o); }";
    json_stringify_undefined_in_a_loop => "for (;;) { JSON.stringify(undefined); }";
    json_stringify_empty_replacer_array_in_a_loop => "for (;;) { JSON.stringify({ a: 1 }, []); }";
}

// The charge must not change what is written: each answer is the exact text the engine wrote before it. Answers are
// ASCII-only (vis) because script_answer reads the returned bytes one by one.
const VIS: &str = r#"function vis(t) { return t.replace(/[^ -~]/g, function (c) { return '<' + c.charCodeAt(0).toString(16) + '>'; }); } "#;

fn json_answer(name: &str, body: &str) -> String {
    script_answer(name, &format!("{VIS}{body}"))
}

// ADR-0182 D9: the output buffer is counted by its growth, so an output that fits the 24 MiB heap without the patch (16,000
// strings of 1 KiB, 16.4M characters) still does, and no later change moves that boundary down unseen.
fn json_stringify_array_of_16000_strings_of_1ki_fits_the_heap() {
    let Some(sh) = shared() else { return };
    let body = r#"function invoke(i){ try { var a = Array(16000).fill('x'.repeat(1024)); return 'ok:' + JSON.stringify(a).length; } catch (e) { return 'threw:' + e.name + ':' + e.message; } }"#;
    // About 2G fuel of quoting: more than the harness's safety net.
    let r = run_with_fuel(sh, body, None, None, 8 * FUEL);
    assert!(
        matches!(&r.outcome, Outcome::Other(s) if s.starts_with("returned Result(Ok(")),
        "the call did not return a value: {}",
        r.answer
    );
    let answer: String =
        r.answer.split("U8(").skip(1).filter_map(|s| s.split(')').next()?.parse::<u8>().ok()).map(char::from).collect();
    assert_eq!(answer, "ok:16432001", "16000 strings of 1 KiB");
}

// The same boundary for the output of a wide string after a narrow one, and of escapes that double it: each completes at a size
// the unpatched engine's one growth fits (it fits 6.24M characters before a wide one, and 11,218 strings of 1,024 quotes).
fn json_stringify_fits_the_heap(name: &str, script: &str, want: &str) {
    let Some(sh) = shared() else { return };
    let r = run_with_fuel(
        sh,
        &format!(
            "function invoke(i){{ try {{ {script} }} catch (e) {{ return 'threw:' + e.name + ':' + e.message; }} }}"
        ),
        None,
        None,
        12 * FUEL,
    );
    assert!(
        matches!(&r.outcome, Outcome::Other(s) if s.starts_with("returned Result(Ok(")),
        "{name}: the call did not return a value: {}",
        r.answer
    );
    let answer: String =
        r.answer.split("U8(").skip(1).filter_map(|s| s.split(')').next()?.parse::<u8>().ok()).map(char::from).collect();
    assert_eq!(answer, want, "{name}");
}

fn json_stringify_of_6_24m_narrow_characters_then_a_wide_one_fits_the_heap() {
    json_stringify_fits_the_heap(
        "narrow then wide",
        "var s = 'a'.repeat(6240000), a = [s, String.fromCharCode(256)]; return 'ok:' + JSON.stringify(a).length;",
        "ok:6240008",
    );
}

fn json_stringify_of_11218_strings_of_1ki_quotes_fits_the_heap() {
    json_stringify_fits_the_heap(
        "11218 strings of 1 Ki quotes",
        "var a = Array(11218).fill('\"'.repeat(1024)); return 'ok:' + JSON.stringify(a).length;",
        "ok:23008119",
    );
}

// A string that is wide only through a lone surrogate quotes to ASCII (the surrogate is written as \uXXXX), so its output stays 8-bit,
// as the unpatched engine's does: widening it would double the bytes. 4,760,000 characters twice fits the unpatched engine's heap, which a wide output would not.
fn json_stringify_of_a_string_wide_through_a_lone_surrogate_twice_fits_the_heap() {
    json_stringify_fits_the_heap(
        "array of two",
        "var s = 'a'.repeat(4760000) + String.fromCharCode(0xd800); return 'ok:' + JSON.stringify([s, s]).length;",
        "ok:9520019",
    );
}

fn json_stringify_of_two_members_wide_through_a_lone_surrogate_fits_the_heap() {
    json_stringify_fits_the_heap(
        "object of two",
        "var s = 'a'.repeat(4760000) + String.fromCharCode(0xd800); return 'ok:' + JSON.stringify({ k: s, j: s }).length;",
        "ok:9520027",
    );
}

fn json_stringify_output_of_strings_that_need_escapes() {
    let body = r#"return 'ok:' + vis(JSON.stringify('a"b\\c\n\t\u0001\u001f/')) + vis(JSON.stringify('\u2028\u2029\ud800x\udfff')) + vis(JSON.stringify('\u0100\u00e9\ud83d\ude00'));"#;
    let a = json_answer("escapes", body);
    assert_one_of(
        "escapes",
        &a,
        &[r#"ok:"a\"b\\c\n\t\u0001\u001f/""<2028><2029>\ud800x\udfff""<100><e9><d83d><de00>""#],
    );
}

fn json_stringify_output_of_a_large_string_keeps_every_character() {
    let body = r#"var s = 'ab'.repeat(1 << 19), r = JSON.stringify(s); return 'ok:' + r.length + ',' + (r === '"' + s + '"') + ',' + JSON.parse(r).length;"#;
    let a = json_answer("large string", body);
    assert_one_of("large string", &a, &["ok:1048578,true,1048576"]);
}

fn json_stringify_output_of_a_large_escaped_string_keeps_every_character() {
    let body = r#"var s = '"\\'.repeat(1 << 17), r = JSON.stringify(s), want = '"' + '\\"\\\\'.repeat(1 << 17) + '"'; return 'ok:' + r.length + ',' + (r === want) + ',' + (JSON.parse(r) === s);"#;
    let a = json_answer("large escaped string", body);
    assert_one_of("large escaped string", &a, &["ok:524290,true,true"]);
}

fn json_stringify_output_of_a_wide_string_keeps_every_character() {
    let body = r#"var s = '\u0100\u2603'.repeat(1 << 18), r = JSON.stringify(s); return 'ok:' + r.length + ',' + (r === '"' + s + '"') + ',' + (JSON.parse(r) === s);"#;
    let a = json_answer("wide string", body);
    assert_one_of("wide string", &a, &["ok:524290,true,true"]);
}

fn json_stringify_output_of_keys_values_and_string_objects() {
    let body = r#"var o = {}; o['k"' + 'x'.repeat(1 << 16)] = new String('v\n'); o.b = ['a', new String('b'), 1, null, undefined, true]; var r = JSON.stringify(o); return 'ok:' + r.length + ',' + vis(r.slice(0, 6)) + ',' + vis(r.slice(-45)) + ',' + JSON.parse(r).b.length;"#;
    let a = json_answer("keys and string objects", body);
    assert_one_of(
        "keys and string objects",
        &a,
        &[r#"ok:65580,{"k\"x,xxxxxx":"v\n","b":["a","b",1,null,null,true]},6"#],
    );
}

fn json_stringify_output_with_indent_and_replacer_is_unchanged() {
    let body = r#"return 'ok:' + JSON.stringify({ a: 'x"y', b: ['z'] }, null, 2).replace(/\n/g, '|') + JSON.stringify({ a: 'p', b: 'q' }, ['b']) + JSON.stringify({ a: 'p' }, function (k, v) { return typeof v === 'string' ? v + '"' : v; });"#;
    let a = json_answer("indent and replacer", body);
    assert_one_of("indent and replacer", &a, &[r#"ok:{|  "a": "x\"y",|  "b": [|    "z"|  ]|}{"b":"q"}{"a":"p\""}"#]);
}

// Grouped test drivers covering every builtin deadline, floor, reentrancy, and semantics case.
#[test]
fn builtin_deadline_batch_01() {
    batch!(
        json_stringify_100k_properties_in_a_loop,
        json_stringify_replacer_array_of_32k_keys_in_a_loop,
        json_stringify_getters_in_a_loop,
        json_stringify_to_json_members_in_a_loop,
        json_stringify_with_indent_in_a_loop,
        object_keys_50k_properties_in_a_loop,
        for_in_30k_properties_in_a_loop,
        object_entries_5k_properties_in_a_loop,
        object_values_20k_properties_in_a_loop,
        object_keys_30k_integer_keys_in_a_loop,
        for_in_30k_integer_keys_in_a_loop,
        for_in_50k_integer_keys_in_a_loop,
        json_stringify_30k_integer_keys_in_a_loop,
        json_stringify_60k_integer_keys_in_a_loop,
        typedarray_join_long_narrow_separator_in_a_loop,
        typedarray_join_long_wide_separator_in_a_loop,
        typedarray_join_few_elements_with_a_huge_wide_separator_in_a_loop,
        typedarray_to_locale_string_long_results_in_a_loop,
        typedarray_to_locale_string_wide_results_in_a_loop,
        string_indexof_in_a_loop,
        string_indexof_quadratic,
        string_lastindexof_quadratic,
        string_split_quadratic,
        string_repeat_in_a_loop,
        array_join_in_a_loop,
        json_parse_in_a_loop,
        bigint_multiply,
        bigint_divide,
        bigint_to_string,
        bigint_parse,
        arraylike_copywithin,
        arraylike_reverse,
        arraylike_splice,
        typedarray_set_from_arraylike,
        string_normalize,
        sort_of_aliased_long_strings,
        bigint_divide_small_by_huge,
        bigint_remainder_small_by_huge,
        bigint_remainder_mid_by_huge,
        bigint_divide_negatives_small_by_huge,
        bigint_divide_small_by_two_limbs,
        bigint_parse_spaces,
        bigint_parse_many_spaces,
        bigint_parse_hex_zeros,
        bigint_parse_zeros,
        bigint_equals_zeros,
        bigint_parse_spaces_then_digit,
        bigint_less_than_spaces_then_digit,
        bigint_parse_hex_prefix,
        bigint_parse_binary_prefix,
        bigint_parse_octal_prefix,
        bigint_equals_hex_string,
        bigint_to_string_radix32_in_a_loop,
        bigint_to_string_radix36_in_a_loop,
        bigint_to_string_negative_hex_in_a_loop,
        string_normalize_nfkd_expanding,
        string_normalize_nfkc_expanding,
        string_normalize_long_insertion,
        string_normalize_long_class_lookup,
        string_normalize_long_class_lookup_composed,
        string_normalize_short_text_in_a_loop,
        bigint_divide_one_limb,
        bigint_pow,
        bigint_to_string_binary,
        bigint_parse_hex,
        bigint_equals_string,
        bigint_less_than_string,
        string_normalize_nfc_high,
        string_normalize_nfd_ascii,
        string_normalize_nfc_latin1,
        string_normalize_compose_scan,
        string_locale_compare_marks,
        string_locale_compare_very_long_latin1,
        string_locale_compare_long_latin1,
        control_empty_loop,
        control_arithmetic_loop,
    );
}

#[test]
fn builtin_deadline_batch_02() {
    batch!(
        control_regexp_backtracking,
        json_parse_small_in_a_loop,
        join_small_in_a_loop,
        sort_small_strings_in_a_loop,
        sort_of_100k_short_strings,
        sort_of_100k_doubles,
        sort_of_100k_denormal_doubles,
        sort_of_100k_huge_doubles,
        sort_of_100k_tiny_doubles,
        string_indexof_wide_char_in_ascii_in_a_loop,
        string_includes_wide_char_in_ascii_in_a_loop,
        string_split_wide_char_in_short_ascii_in_a_loop,
        string_split_wide_char_in_ascii_in_a_loop,
        string_replace_wide_char_in_ascii_in_a_loop,
        bigint_multiply_tiny_in_a_loop,
        bigint_divide_tiny_in_a_loop,
        bigint_to_string_tiny_in_a_loop,
        bigint_parse_tiny_in_a_loop,
        bigint_pow_tiny_in_a_loop,
        bigint_multiply_two_limbs_in_a_loop,
        bigint_to_string_binary_tiny_in_a_loop,
        bigint_parse_hex_tiny_in_a_loop,
        bigint_parse_hex_one_chunk_in_a_loop,
        bigint_parse_hex_512_in_a_loop,
        bigint_parse_digits_in_a_loop,
        bigint_to_string_two_limbs_in_a_loop,
        string_normalize_tiny_in_a_loop,
        string_normalize_nfd_tiny_in_a_loop,
        string_normalize_compose_tiny_in_a_loop,
        string_normalize_ascii_tiny_in_a_loop,
        string_locale_compare_tiny_in_a_loop,
        string_normalize_astral,
        string_indexof_tiny_in_a_loop,
        string_includes_tiny_in_a_loop,
        string_split_tiny_in_a_loop,
        string_replace_tiny_in_a_loop,
        string_repeat_tiny_in_a_loop,
        string_repeat_two_chars_in_a_loop,
        string_padstart_tiny_in_a_loop,
        string_padstart_one_char_tiny_in_a_loop,
        string_less_tiny_in_a_loop,
        string_equals_tiny_in_a_loop,
        typedarray_set_one_in_a_loop,
        sort_with_function_comparator_in_a_loop,
        sort_with_native_comparator_in_a_loop,
        sort_of_100k_numbers,
        sort_write_back_in_a_loop,
        sort_of_200k_strings_with_no_ints,
        fast_slice_in_a_loop,
        sort_undefined_in_a_loop,
        sort_trailing_delete_in_a_loop,
        json_stringify_replacer_keys_in_a_loop,
        arraylike_splice_delete_in_a_loop,
        join_long_strings_in_a_loop,
        join_wide_strings_in_a_loop,
        json_parse_rope_in_a_loop,
        json_parse_long_strings_in_a_loop,
        json_parse_33_long_strings_in_a_loop,
        json_stringify_long_similar_keys_in_a_loop,
        string_compare_long_in_a_loop,
        string_equals_long_in_a_loop,
        string_rope_compare_long_in_a_loop,
        string_rope_equals_long_in_a_loop,
        string_startswith_long_in_a_loop,
        string_startswith_short_in_a_loop,
        string_startswith_mixed_in_a_loop,
        string_includes_quadratic,
        string_replace_quadratic,
        string_split_many_pieces_in_a_loop,
        string_indexof_short_needle_in_a_loop,
        string_lastindexof_short_needle_in_a_loop,
        string_indexof_found_in_a_loop,
        string_indexof_absent_in_a_loop,
        string_indexof_char_found_in_a_loop,
        string_indexof_char_absent_in_a_loop,
        string_lastindexof_char_found_in_a_loop,
    );
}

#[test]
fn builtin_deadline_batch_03() {
    batch!(
        string_lastindexof_char_absent_in_a_loop,
        string_split_absent_in_a_loop,
        string_split_over_a_window_in_a_loop,
        string_split_far_in_a_loop,
        string_split_no_match_in_a_loop,
        string_replaceall_many_in_a_loop,
        array_includes_long_strings_in_a_loop,
        array_indexof_long_strings_in_a_loop,
        array_lastindexof_long_strings_in_a_loop,
        string_split_dense_in_a_loop,
        string_split_dense_wide_in_a_loop,
        string_replace_dense_in_a_loop,
        string_replace_dense_wide_in_a_loop,
        string_indexof_dense_in_a_loop,
        string_indexof_dense_wide_in_a_loop,
        string_indexof_dense_narrow_in_wide_in_a_loop,
        string_indexof_dense_wide_in_narrow_in_a_loop,
        string_lastindexof_dense_wide_in_a_loop,
        string_split_empty_in_a_loop,
        string_replaceall_empty_in_a_loop,
        string_compare_mixed_in_a_loop,
        string_equals_mixed_in_a_loop,
        array_includes_mixed_strings_in_a_loop,
        string_padstart_wide_in_a_loop,
        string_padstart_long_filler_in_a_loop,
        string_padend_long_this_in_a_loop,
        string_padstart_long_this_in_a_loop,
        string_padend_wide_this_in_a_loop,
        string_padend_long_wide_this_in_a_loop,
        string_padstart_long_wide_this_in_a_loop,
        string_padend_wide_filler_in_a_loop,
        string_padstart_wide_filler_in_a_loop,
        string_padstart_long_filler_into_wide_in_a_loop,
        string_padend_long_filler_into_wide_in_a_loop,
        string_padstart_short_filler_into_wide_in_a_loop,
        string_padstart_wide_filler_of_pairs_in_a_loop,
        string_repeat_wide_in_a_loop,
        string_padstart_three_in_a_loop,
        string_padstart_of_a_number_in_a_loop,
        string_split_failed_candidate_in_a_loop,
        string_split_short_miss_in_a_loop,
        string_padend_long_this_into_wide_in_a_loop,
        string_padstart_long_this_into_wide_in_a_loop,
        string_padend_huge_this_into_wide_in_a_loop,
        string_padend_1m_wide_this_in_a_loop,
        string_padstart_long_filler_copies_in_a_loop,
        string_padstart_long_filler_remainder_in_a_loop,
        string_repeat_long_wide_in_a_loop,
        string_padstart_filler_remainder_into_wide_in_a_loop,
        string_split_miss_at_the_end_in_a_loop,
        string_padstart_in_a_loop,
        string_repeat_one_char_in_a_loop,
        json_parse_long_keys_in_a_loop,
        deadline_ends_string_indexof_quadratic,
        deadline_ends_bigint_multiply,
        deadline_ends_bigint_pow,
        deadline_ends_bigint_to_string_binary,
        deadline_ends_string_normalize,
        deadline_ends_string_locale_compare,
        deadline_ends_arraylike_copywithin,
        arraylike_concat,
        arraylike_flat,
        map_has_rope_key_in_a_loop,
        set_add_rope_key_in_a_loop,
        map_has_flat_long_key_in_a_loop,
        set_add_flat_long_key_in_a_loop,
        map_set_flat_long_key_in_a_loop,
        property_lookup_fresh_long_keys_in_a_loop,
        map_has_key_under_the_chunk_in_a_loop,
        map_has_rope_under_the_chunk_in_a_loop,
        map_has_many_leaf_rope_under_the_chunk_in_a_loop,
        map_has_many_leaf_long_rope_in_a_loop,
        property_lookup_fresh_keys_under_the_chunk_in_a_loop,
        deadline_ends_arraylike_concat,
        deadline_ends_arraylike_flat,
        deadline_ends_map_has_rope_key,
    );
}

#[test]
fn builtin_deadline_batch_04() {
    batch!(
        deadline_ends_set_add_rope_key,
        reentrancy_copywithin,
        reentrancy_reverse,
        reentrancy_sort,
        reentrancy_indexof,
        reentrancy_typedarray_set,
        iterator_includes_arraylike,
        iterator_drop_arraylike,
        iterator_join_arraylike,
        iterator_sum_precise_arraylike,
        set_is_disjoint_from_arraylike_keys,
        set_union_arraylike_keys,
        regexp_replace_delete_fast_path,
        regexp_split_collect_loop,
        regexp_replace_collect_loop,
        regexp_match_collect_loop,
        regexp_back_reference,
        regexp_named_back_reference,
        substitution_unterminated_named_group,
        substitution_per_match_output,
        substitution_no_dollar_long,
        substitution_unterminated_named_group_long_scan,
        substitution_unterminated_named_group_scan_in_a_loop,
        substitution_unterminated_named_group_short_pattern,
        substitution_text_in_a_loop,
        substitution_text_before_a_token_in_a_loop,
        substitution_sparse_tokens,
        substitution_sparse_tokens_long_pattern,
        substitution_named_group_dense,
        substitution_long_copy_short_pattern,
        json_stringify_sparse_replacer_array,
        json_stringify_property_list_walk,
        proxy_own_keys_duplicate_check,
        proxy_own_keys_invariant_check,
        typedarray_indexof_in_a_loop,
        typedarray_lastindexof_in_a_loop,
        typedarray_includes_in_a_loop,
        typedarray_reverse_in_a_loop,
        typedarray_fill_one_call_at_the_heap_maximum,
        typedarray_copywithin_one_call_at_the_heap_maximum,
        arraybuffer_resize_grow_one_call_at_the_heap_maximum,
        arraybuffer_transfer_grow_one_call_at_the_heap_maximum,
        typedarray_slice_overlapping_species_in_a_loop,
        map_set_small_int_keys_in_a_loop,
        set_add_1024_multiple_keys_in_a_loop,
        set_add_consecutive_ipv4_keys_in_a_loop,
        set_add_2_pow_30_plus_keys_in_a_loop,
        set_add_packed_pair_keys_in_a_loop,
        set_add_packed_pair_keys_8192_in_a_loop,
        set_has_absent_packed_pair_key_in_a_loop,
        map_has_absent_int_in_a_loop,
        map_set_round_doubles_in_a_loop,
        typedarray_fill_below_the_piece_in_a_loop,
        typedarray_new_one_call_at_the_heap_maximum,
        typedarray_reverse_below_chunking_in_a_loop,
        typedarray_fill_wide_elements_in_a_loop,
        string_trim_start_long,
        string_trim_end_long,
        string_trim_one_chunk_in_a_loop,
        string_to_upper_case_long,
        string_to_lower_case_wide_long,
        string_is_well_formed_wide_long,
        string_to_well_formed_wide_long,
        global_escape_long,
        global_unescape_long,
        encode_uri_component_long,
        encode_uri_long,
        decode_uri_component_long,
        decode_uri_long,
        regexp_escape_long,
        string_to_upper_case_latin1_long,
        string_to_lower_case_latin1_long,
        string_to_upper_case_sharp_s_long,
        string_to_upper_case_ligature_long,
        string_to_upper_case_three_wide_long,
        string_to_lower_case_kelvin_long,
    );
}

#[test]
fn builtin_deadline_batch_05() {
    batch!(
        string_to_lower_case_sigma_pairs_long,
        string_to_lower_case_sigmas_long,
        string_trim_start_wide_space_long,
        string_trim_end_wide_space_long,
        string_trim_end_line_separator_long,
        string_to_well_formed_lone_lead_long,
        string_to_well_formed_lone_trail_long,
        global_escape_end_of_the_set_long,
        global_escape_wide_long,
        global_escape_latin1_long,
        global_unescape_bad_sequences_long,
        global_unescape_lone_percent_long,
        encode_uri_component_marks_long,
        encode_uri_reserved_long,
        encode_uri_latin1_long,
        regexp_escape_wide_long,
        regexp_escape_wide_mid_long,
        regexp_escape_cjk_long,
        regexp_escape_wide_space_long,
        regexp_escape_hex_long,
        regexp_escape_underscore_long,
        string_to_lower_case_sigma_after_marks_long,
        string_to_lower_case_sigma_after_apostrophes_long,
        string_to_lower_case_sigma_before_apostrophes_long,
        rope_flatten_wide_in_a_loop,
        rope_flatten_mixed_width_in_a_loop,
        rope_flatten_8_bit_in_a_loop,
        typedarray_fill_then_includes_in_a_loop,
        typedarray_new_then_indexof_in_a_loop,
        typedarray_with_one_call_at_the_heap_maximum,
        typedarray_new_from_typedarray_one_call_at_the_heap_maximum,
        typedarray_to_reversed_one_call_at_the_heap_maximum,
        typedarray_with_in_a_loop,
        typedarray_new_from_typedarray_in_a_loop,
        iterator_includes_holey_fast_array,
        iterator_includes_new_array_values,
        iterator_includes_arguments,
        iterator_sum_precise_holey_fast_array,
        set_is_disjoint_from_holey_fast_array_keys,
        iterator_includes_typed_array,
        set_of_wide_string_over_a_growing_heap,
        iterator_includes_string,
        iterator_includes_fast_array,
        iterator_sum_precise_typed_array,
        iterator_from_wide_string_in_a_loop,
        iterator_spread_wide_string_in_a_loop,
        iterator_to_array_wide_string_in_a_loop,
        aggregate_error_of_wide_string_in_a_loop,
        typed_array_of_wide_string_iterable_in_a_loop,
        iterator_from_map_entries_in_a_loop,
        iterator_spread_map_in_a_loop,
        iterator_spread_array_entries_in_a_loop,
        set_of_array_in_a_loop,
        map_of_pairs_in_a_loop,
        map_of_map_in_a_loop,
        object_from_entries_of_map_in_a_loop,
        object_from_entries_of_pairs_in_a_loop,
        weak_set_of_objects_in_a_loop,
        map_group_by_in_a_loop,
        object_group_by_in_a_loop,
        object_group_by_distinct_keys_in_a_loop,
        map_set_of_small_integers_in_a_loop,
        set_of_3000_integers_in_a_loop,
        spread_of_a_fast_array_in_a_loop,
        array_from_arraylike_in_a_loop,
        array_from_arraylike_mapped_in_a_loop,
        regexp_replace_global_plain_in_a_loop,
        regexp_replace_global_over_a_growing_heap,
        regexp_replace_global_function_over_a_growing_heap,
        regexp_replace_custom_exec_long_result,
        regexp_split_custom_exec_long_result,
        regexp_replace_global_two_groups_in_a_loop,
        regexp_replace_global_ten_groups_in_a_loop,
        regexp_replace_global_named_group_in_a_loop,
        regexp_replace_global_forty_groups_function_in_a_loop,
        regexp_replace_global_alternation_of_twenty_groups_function_in_a_loop,
    );
}

#[test]
fn builtin_deadline_batch_06() {
    batch!(
        regexp_replace_global_ten_named_groups_function_in_a_loop,
        regexp_split_ten_groups_in_a_loop,
        regexp_exec_indices_two_groups_in_a_loop,
        regexp_exec_indices_named_groups_in_a_loop,
        regexp_short_back_references,
        proxy_own_keys_lookup_of_extensible_target,
        json_stringify_property_list_members,
        object_keys_of_a_large_object,
        regexp_source_long_in_a_loop,
        regexp_escape_in_a_loop,
        for_of_tiny_in_a_loop,
        typedarray_indexof_tiny_in_a_loop,
        typedarray_includes_tiny_in_a_loop,
        typedarray_lastindexof_tiny_in_a_loop,
        typedarray_reverse_tiny_in_a_loop,
        typedarray_fill_tiny_in_a_loop,
        typedarray_copywithin_tiny_in_a_loop,
        typedarray_set_typedarray_tiny_in_a_loop,
        arraybuffer_resize_tiny_in_a_loop,
        string_trim_tiny_in_a_loop,
        string_to_upper_case_tiny_in_a_loop,
        string_to_lower_case_tiny_in_a_loop,
        string_is_well_formed_tiny_in_a_loop,
        string_to_well_formed_tiny_in_a_loop,
        global_escape_tiny_in_a_loop,
        global_unescape_tiny_in_a_loop,
        encode_uri_component_tiny_in_a_loop,
        encode_uri_tiny_in_a_loop,
        decode_uri_component_tiny_in_a_loop,
        regexp_source_tiny_in_a_loop,
        regexp_escape_tiny_in_a_loop,
        reentrancy_iterator_step,
        reentrancy_json_sparse_replacer_array,
        reentrancy_proxy_own_keys,
        reentrancy_regexp_replace_delete,
        reentrancy_regexp_back_reference,
        reentrancy_regexp_short_back_references,
        reentrancy_iterator_holey_fast_array,
        reentrancy_iterator_holey_fast_array_caught,
        reentrancy_iterator_arguments,
        reentrancy_iterator_typed_array,
        reentrancy_typedarray_fill,
        reentrancy_typedarray_copywithin,
        reentrancy_typedarray_slice,
        iterator_includes_tiny_in_a_loop,
        iterator_drop_tiny_in_a_loop,
        iterator_sum_precise_tiny_in_a_loop,
        set_union_tiny_in_a_loop,
        set_is_disjoint_from_setlike_tiny_in_a_loop,
        regexp_replace_delete_tiny_in_a_loop,
        regexp_back_reference_tiny_in_a_loop,
        regexp_named_back_reference_tiny_in_a_loop,
        regexp_split_tiny_in_a_loop,
        regexp_match_global_tiny_in_a_loop,
        regexp_replace_global_tiny_in_a_loop,
        regexp_match_all_tiny_in_a_loop,
        substitution_named_group_tiny_in_a_loop,
        substitution_unterminated_named_group_tiny_in_a_loop,
        substitution_per_match_tiny_in_a_loop,
        json_stringify_replacer_array_tiny_in_a_loop,
        proxy_own_keys_tiny_in_a_loop,
        proxy_own_keys_invariant_tiny_in_a_loop,
        typedarray_slice_tiny_in_a_loop,
        arraybuffer_slice_tiny_in_a_loop,
        arraybuffer_transfer_tiny_in_a_loop,
        decode_uri_tiny_in_a_loop,
        typedarray_fill_in_a_loop,
        typedarray_copywithin_in_a_loop,
        typedarray_slice_in_a_loop,
        typedarray_set_typedarray_in_a_loop,
        arraybuffer_slice_in_a_loop,
        arraybuffer_resize_in_a_loop,
        arraybuffer_transfer_in_a_loop,
        regexp_replace_global_254_captures_in_a_loop,
        regexp_replace_global_254_captures_function_in_a_loop,
        regexp_replace_function_result_64k_in_a_loop,
    );
}

#[test]
fn builtin_deadline_batch_07() {
    batch!(
        regexp_replace_function_result_1m_in_a_loop,
        regexp_replace_function_result_wide_64k_in_a_loop,
        regexp_replace_function_result_wide_1m_in_a_loop,
        regexp_replace_function_result_into_wide_output_in_a_loop,
        regexp_replace_function_result_non_global_in_a_loop,
        string_replace_function_result_in_a_loop,
        spread_of_a_31_element_array_in_a_loop,
        spread_of_a_32_element_array_in_a_loop,
        control_spread_of_a_33_element_array_in_a_loop,
        array_from_31_element_arraylike_in_a_loop,
        control_array_from_33_element_arraylike_in_a_loop,
        regexp_replace_global_31_results_in_a_loop,
        control_regexp_replace_global_33_results_in_a_loop,
        regexp_exec_indices_254_named_groups_in_a_loop,
        function_apply_holey_array_in_a_loop,
        reflect_apply_holey_array_in_a_loop,
        reflect_construct_holey_array_in_a_loop,
        function_apply_arraylike_in_a_loop,
        function_apply_dense_array_in_a_loop,
        typedarray_new_from_arraylike_holes_in_a_loop,
        typedarray_new_from_arraylike_holes_4m,
        typedarray_new_from_arraylike_data_in_a_loop,
        typedarray_new_from_arraylike_wide_elements_in_a_loop,
        typedarray_new_from_dense_array_without_iterator_in_a_loop,
        typedarray_new_from_holey_array_without_iterator_in_a_loop,
        typedarray_new_from_typedarray_u8_to_f64_in_a_loop,
        typedarray_new_from_typedarray_u8_to_u16_in_a_loop,
        typedarray_new_from_typedarray_f64_to_i32_in_a_loop,
        typedarray_new_from_typedarray_f64_to_f16_in_a_loop,
        typedarray_new_from_typedarray_i32_to_u8c_in_a_loop,
        typedarray_new_from_typedarray_bigint_to_biguint_in_a_loop,
        typedarray_from_arraylike_in_a_loop,
        typedarray_from_typedarray_in_a_loop,
        typedarray_from_array_in_a_loop,
        typedarray_of_many_arguments_in_a_loop,
        typedarray_new_from_31_element_arraylike_in_a_loop,
        control_typedarray_new_from_33_element_arraylike_in_a_loop,
        typedarray_new_from_31_element_typedarray_in_a_loop,
        control_typedarray_new_from_33_element_typedarray_in_a_loop,
        typedarray_from_31_element_arraylike_in_a_loop,
        control_typedarray_from_33_element_arraylike_in_a_loop,
        typedarray_new_from_iterable_of_64k_in_a_loop,
        control_typedarray_new_from_typedarray_same_type_in_a_loop,
        typedarray_from_mapfn_throwing_on_the_last_of_64k_in_a_loop,
        typedarray_new_from_iterator_whose_last_item_is_a_symbol_in_a_loop,
        typedarray_new_from_iterator_throwing_after_64k_in_a_loop,
        typedarray_new_from_tiny_arraylike_in_a_loop,
        typedarray_new_from_tiny_typedarray_conversion_in_a_loop,
        typedarray_from_tiny_arraylike_in_a_loop,
        typedarray_from_tiny_typedarray_in_a_loop,
        deadline_ends_typedarray_new_from_arraylike,
        deadline_ends_typedarray_new_from_arraylike_wide,
        deadline_ends_typedarray_new_from_holey_array_without_iterator,
        deadline_ends_typedarray_new_from_typedarray_conversion,
        deadline_ends_typedarray_new_from_typedarray_bigint_conversion,
        deadline_ends_typedarray_from_arraylike,
        deadline_ends_typedarray_from_holey_array,
        reentrancy_typedarray_new_from_arraylike,
        reentrancy_typedarray_new_from_typedarray,
        reentrancy_typedarray_from_arraylike,
        reentrancy_typedarray_from_typedarray,
        array_with_arraylike_in_a_loop,
        array_with_holey_array_in_a_loop,
        array_with_dense_array_in_a_loop,
        array_to_spliced_arraylike_in_a_loop,
        array_to_spliced_arraylike_middle_in_a_loop,
        array_to_spliced_holey_array_in_a_loop,
        array_to_spliced_dense_array_in_a_loop,
        array_to_sorted_arraylike_in_a_loop,
        array_to_sorted_holey_array_in_a_loop,
        array_to_sorted_dense_array_in_a_loop,
        string_raw_arraylike_in_a_loop,
        string_raw_array_of_strings_in_a_loop,
        string_raw_with_substitutions_in_a_loop,
        typedarray_join_in_a_loop,
        typedarray_join_with_separator_in_a_loop,
    );
}

#[test]
fn builtin_deadline_batch_08() {
    batch!(
        typedarray_join_wide_elements_in_a_loop,
        typedarray_to_locale_string_in_a_loop,
        typedarray_slice_species_of_another_type_in_a_loop,
        typedarray_slice_species_of_a_shorter_view_in_a_loop,
        array_with_31_element_arraylike_in_a_loop,
        control_array_with_33_element_arraylike_in_a_loop,
        array_to_spliced_31_element_arraylike_in_a_loop,
        control_array_to_spliced_33_element_arraylike_in_a_loop,
        array_to_sorted_31_element_arraylike_in_a_loop,
        control_array_to_sorted_33_element_arraylike_in_a_loop,
        string_raw_31_element_arraylike_in_a_loop,
        control_string_raw_33_element_arraylike_in_a_loop,
        typedarray_join_31_elements_in_a_loop,
        control_typedarray_join_33_elements_in_a_loop,
        typedarray_slice_species_31_elements_in_a_loop,
        control_typedarray_slice_species_33_elements_in_a_loop,
        json_stringify_31_property_object_in_a_loop,
        control_json_stringify_33_property_object_in_a_loop,
        array_with_tiny_in_a_loop,
        array_to_spliced_tiny_in_a_loop,
        array_to_sorted_tiny_in_a_loop,
        array_with_tiny_arraylike_in_a_loop,
        string_raw_tiny_in_a_loop,
        typedarray_join_tiny_in_a_loop,
        typedarray_slice_species_tiny_in_a_loop,
        json_stringify_tiny_object_in_a_loop,
        json_stringify_tiny_object_with_replacer_array_in_a_loop,
        deadline_ends_array_with_arraylike,
        deadline_ends_array_to_spliced_arraylike,
        deadline_ends_array_to_sorted_arraylike,
        deadline_ends_string_raw_arraylike,
        deadline_ends_typedarray_join,
        deadline_ends_typedarray_join_wide_elements,
        deadline_ends_typedarray_slice_species_of_another_type,
        deadline_ends_array_with_dense_array,
        deadline_ends_json_stringify_100k_properties,
        deadline_ends_object_keys_integer_keys,
        deadline_ends_for_in_integer_keys,
        deadline_ends_json_stringify_integer_keys,
        deadline_ends_typedarray_join_wide_separator,
        deadline_ends_json_stringify_replacer_array,
        deadline_ends_json_stringify_getters,
        reentrancy_array_with_arraylike,
        reentrancy_array_to_spliced_arraylike,
        reentrancy_array_to_sorted_arraylike,
        reentrancy_string_raw,
        reentrancy_typedarray_join,
        reentrancy_typedarray_join_wide,
        reentrancy_typedarray_slice_species,
        reentrancy_array_with_dense,
        reentrancy_array_to_spliced_dense,
        reentrancy_array_to_sorted_dense,
        reentrancy_json_stringify_properties,
        reentrancy_json_stringify_replacer_array,
        json_parse_text_of_300_long_strings_in_a_loop,
        json_parse_text_of_300_long_wide_strings_in_a_loop,
        json_parse_text_of_300_long_latin1_strings_in_a_loop,
        json_parse_text_of_200k_integer_keys_in_a_loop,
        control_json_parse_text_of_150_long_strings_in_a_loop,
        json_parse_one_ascii_string_literal_of_1mi_in_a_loop,
        json_parse_one_latin1_string_literal_of_1mi_in_a_loop,
        json_parse_one_wide_string_literal_of_1mi_in_a_loop,
        json_parse_one_string_literal_of_1mi_escapes_in_a_loop,
        json_parse_one_string_literal_of_1mi_hex_escapes_in_a_loop,
        control_json_parse_one_ascii_string_literal_of_300k_in_a_loop,
        control_json_parse_one_wide_string_literal_of_100k_in_a_loop,
        control_json_parse_text_of_1023_chars_in_a_loop,
        control_json_parse_text_of_1025_chars_in_a_loop,
        json_parse_reviver_over_array_of_5k_in_a_loop,
        json_parse_reviver_over_array_of_50k_in_a_loop,
        json_parse_reviver_over_object_of_5k_properties_in_a_loop,
        json_parse_reviver_over_object_of_5k_integer_keys_in_a_loop,
        json_parse_reviver_that_deletes_over_array_of_5k_in_a_loop,
        json_parse_reviver_over_nested_arrays_in_a_loop,
        json_parse_reviver_over_31_element_array_in_a_loop,
        control_json_parse_reviver_over_33_element_array_in_a_loop,
    );
}

#[test]
fn builtin_deadline_batch_09() {
    batch!(
        json_parse_reviver_tiny_in_a_loop,
        json_parse_reviver_tiny_object_in_a_loop,
        proxy_own_keys_object_keys_with_descriptor_trap_in_a_loop,
        proxy_own_keys_json_stringify_with_descriptor_trap_in_a_loop,
        proxy_own_keys_object_entries_with_descriptor_trap_in_a_loop,
        proxy_own_keys_for_in_with_descriptor_trap_in_a_loop,
        control_proxy_own_keys_reflect_own_keys_in_a_loop,
        proxy_own_keys_object_spread_with_descriptor_trap_in_a_loop,
        proxy_own_keys_object_rest_with_descriptor_trap_in_a_loop,
        proxy_own_keys_object_assign_with_descriptor_trap_in_a_loop,
        proxy_own_keys_get_own_property_descriptors_with_descriptor_trap_in_a_loop,
        proxy_own_keys_is_frozen_with_descriptor_trap_in_a_loop,
        proxy_own_keys_freeze_with_descriptor_trap_in_a_loop,
        proxy_own_keys_object_values_with_descriptor_trap_in_a_loop,
        object_spread_of_12k_properties_in_a_loop,
        object_assign_of_12k_properties_in_a_loop,
        object_get_own_property_descriptors_of_2k_properties_in_a_loop,
        object_freeze_of_40k_properties_in_a_loop,
        json_parse_4mi_of_spaces_in_a_loop,
        json_parse_4mi_of_newlines_in_a_loop,
        json_parse_number_of_1mi_digits_in_a_loop,
        json_parse_number_with_1mi_fraction_digits_in_a_loop,
        json_parse_number_with_1mi_exponent_digits_in_a_loop,
        json_parse_identifier_of_1mi_characters_in_a_loop,
        json_parse_number_error_after_4mi_of_newlines_in_a_loop,
        json_parse_number_error_after_4mi_of_spaces_in_a_loop,
        json_parse_number_error_after_4mi_of_crlf_in_a_loop,
        json_parse_syntax_error_after_4mi_of_newlines_in_a_loop,
        json_parse_100k_numbers_of_17_digits_and_e300_in_a_loop,
        json_parse_100k_numbers_of_e_minus_300_in_a_loop,
        json_parse_100k_numbers_of_e500_in_a_loop,
        json_parse_5k_integers_of_600_digits_and_e_minus_100_in_a_loop,
        json_parse_5k_integers_of_800_digits_and_e_minus_300_in_a_loop,
        json_parse_5k_integers_of_300_digits_in_a_loop,
        json_parse_3k_integers_of_1100_digits_and_e_minus_900_in_a_loop,
        json_parse_5k_fractions_of_800_digits_and_e300_in_a_loop,
        json_parse_3k_fractions_of_1000_leading_zeros_in_a_loop,
        json_parse_reviver_replacing_20k_objects_in_a_loop,
        reentrancy_json_parse_reviver_over_array,
        reentrancy_json_parse_reviver_over_object,
        json_stringify_1mi_string_in_a_loop,
        json_stringify_256ki_quotes_needing_escapes_in_a_loop,
        json_stringify_object_with_a_1mi_key_in_a_loop,
        json_stringify_string_object_of_1mi_in_a_loop,
        json_stringify_wide_512ki_string_in_a_loop,
        json_stringify_object_of_64_values_of_16ki_in_a_loop,
        json_stringify_64ki_control_characters_in_a_loop,
        json_stringify_64ki_lone_surrogates_in_a_loop,
        json_stringify_256ki_wide_quotes_in_a_loop,
        json_stringify_256ki_narrow_then_one_wide_character_in_a_loop,
        json_stringify_array_of_four_256ki_strings_and_a_wide_one_in_a_loop,
        json_stringify_4mi_quotes_in_a_loop,
        json_stringify_3mi_text_then_1mi_quotes_in_a_loop,
        json_stringify_1_5mi_control_characters_in_a_loop,
        json_stringify_1_5mi_lone_surrogates_in_a_loop,
        json_stringify_1_5mi_newlines_in_a_loop,
        json_stringify_1_5mi_wide_quotes_in_a_loop,
        json_stringify_5000_members_of_36_character_keys_and_37_character_values_in_a_loop,
        json_stringify_5000_members_of_36_character_keys_and_37_character_values_with_indent_in_a_loop,
        json_stringify_5000_members_of_16_character_keys_and_37_character_values_in_a_loop,
        json_stringify_5000_members_of_20_character_keys_and_3_character_values_in_a_loop,
        json_stringify_array_of_5000_strings_of_37_characters_in_a_loop,
        json_stringify_37_character_string_in_a_loop,
        json_stringify_array_of_four_1mi_strings_in_a_loop,
        json_stringify_tiny_string_in_a_loop,
        json_stringify_number_in_a_loop,
        json_stringify_one_member_object_in_a_loop,
        json_stringify_empty_object_in_a_loop,
        json_stringify_empty_array_in_a_loop,
        json_stringify_undefined_in_a_loop,
        json_stringify_empty_replacer_array_in_a_loop,
        string_startswith_mixed_24_in_a_loop_is_charged,
        string_startswith_mixed_32_in_a_loop_is_charged,
        regexp_forward_named_back_references_compile_in_linear_time,
        the_victim_builders_finish_under_the_tick_cap,
        the_reviver_victims_parse_under_the_tick_cap,
    );
}

#[test]
fn builtin_deadline_batch_10() {
    batch!(
        a_stopped_argument_list_never_calls_the_callee,
        reentrancy_interpreted_loop,
        a_cut_off_conversion_in_a_comparison_stops_the_script,
        reentrancy_native_trip,
        iterator_close_runs_no_return_for_an_interrupt,
        iterator_close_runs_return_for_an_ordinary_error,
        the_reentrancy_hooks_fire_for_an_ordinary_error,
        the_tick_cap_environment_reaches_the_runner,
        the_sweep_victims_finish_under_the_tick_cap,
        arraybuffer_resize_moving_every_pass,
        arraybuffer_transfer_moving_every_pass,
        arraybuffer_transfer_to_fixed_length_moving_every_pass,
        arraybuffer_resize_moving_every_pass_with_chunked_growth,
        arraybuffer_transfer_moving_every_pass_with_chunked_growth,
        arraybuffer_transfer_to_fixed_length_moving_every_pass_with_chunked_growth,
        arraybuffer_resize_moves_trip_the_tick_cap,
        arraybuffer_transfer_moves_trip_the_tick_cap,
        arraybuffer_transfer_to_fixed_length_moves_trip_the_tick_cap,
        map_of_4095_small_int_keys_builds_within_the_default_fuel,
        set_of_4095_multiples_of_1024_builds_within_the_default_fuel,
        map_of_6000_round_doubles_builds_within_the_default_fuel,
        typedarray_from_arraylike_whose_getter_shrinks_it_mid_read,
        typedarray_from_arraylike_whose_valueof_throws_mid_read,
        typedarray_from_arraylike_whose_valueof_runs_script_that_rebuilds_the_source,
        typedarray_from_arraylike_proxy_trap_that_throws_mid_read,
        typedarray_from_with_a_species_constructor_whose_mapfn_detaches_the_target,
        typedarray_constructor_whose_new_target_prototype_getter_detaches_the_source,
        typedarray_constructor_whose_new_target_prototype_getter_shrinks_the_source,
        typedarray_conversion_between_types_keeps_the_values,
        typedarray_from_and_constructor_agree_on_array_likes_of_every_length_around_a_chunk,
        the_array_string_join_and_json_victims_finish_under_their_tick_caps,
        array_with_arraylike_whose_getter_deletes_a_later_element,
        array_to_spliced_arraylike_whose_getter_deletes_a_later_element,
        array_to_sorted_arraylike_whose_getter_throws_mid_read,
        array_with_and_to_spliced_proxy_trap_that_throws_mid_read,
        array_to_sorted_whose_comparator_empties_the_source_keeps_the_copy,
        array_copies_agree_with_the_in_place_forms_for_every_length_around_a_chunk,
        array_with_out_of_range_index_throws_before_reading,
        string_raw_whose_raw_element_getter_deletes_a_later_one,
        string_raw_whose_element_conversion_throws_mid_read,
        string_raw_whose_substitution_conversion_throws_mid_read,
        string_raw_agrees_with_a_manual_build_for_every_length_around_a_chunk,
        typedarray_join_whose_separator_detaches_the_buffer,
        typedarray_join_whose_separator_shrinks_the_buffer,
        typedarray_to_locale_string_whose_element_method_detaches_the_buffer,
        typedarray_join_and_slice_agree_with_a_manual_build_for_every_length_around_a_chunk,
        typedarray_slice_species_that_detaches_the_source_mid_construction,
        json_stringify_whose_to_json_deletes_the_later_properties,
        json_stringify_whose_getter_adds_and_deletes_properties_mid_loop,
        json_stringify_whose_replacer_function_throws_mid_loop,
        json_stringify_whose_replacer_array_is_emptied_by_a_getter_mid_read,
        json_stringify_replacer_array_of_numbers_strings_wrappers_and_duplicates,
        json_stringify_of_an_object_with_a_proxy_that_throws_in_get,
        json_stringify_agrees_with_a_manual_build_for_every_property_count_around_a_chunk,
        json_parse_of_string_keys_fits_the_script_heap_at_100k_and_not_at_200k,
        json_parse_reviver_that_throws_mid_walk,
        json_parse_reviver_that_shortens_the_array_it_walks,
        json_parse_reviver_that_deletes_the_members_not_yet_walked,
        json_parse_reviver_over_a_large_array_returns_what_it_is_given_and_what_it_replaces,
        json_parse_reviver_over_a_large_object_keeps_the_member_order,
        proxy_own_keys_trap_that_throws_in_the_descriptor_read_mid_list,
        proxy_own_keys_list_shortened_by_a_descriptor_trap_mid_list,
        json_stringify_array_of_16000_strings_of_1ki_fits_the_heap,
        json_stringify_of_6_24m_narrow_characters_then_a_wide_one_fits_the_heap,
        json_stringify_of_11218_strings_of_1ki_quotes_fits_the_heap,
        json_stringify_of_a_string_wide_through_a_lone_surrogate_twice_fits_the_heap,
        json_stringify_of_two_members_wide_through_a_lone_surrogate_fits_the_heap,
        json_stringify_output_of_strings_that_need_escapes,
        json_stringify_output_of_a_large_string_keeps_every_character,
        json_stringify_output_of_a_large_escaped_string_keeps_every_character,
        json_stringify_output_of_a_wide_string_keeps_every_character,
        json_stringify_output_of_keys_values_and_string_objects,
        json_stringify_output_with_indent_and_replacer_is_unchanged,
    );
}

#[test]
fn builtin_deadline_batch_atomics() {
    batch!(
        atomics_add_in_a_loop,
        atomics_bigint_compare_exchange_in_a_loop,
        atomics_notify_in_a_loop,
        atomics_pause_in_a_loop,
        atomics_wait_refused_in_a_loop,
    );
}
