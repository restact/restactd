//! A host that meters no fuel (an in-process jco driver) stops a script at its deadline by trapping
//! in its `monotonic-clock.now` import, so the JS runner must read the clock at least once per
//! bounded amount of fuel even while a native QuickJS builtin (string search, BigInt arithmetic, a
//! huge array-like loop) runs. The real `js_runner.wasm` runs under wasmtime with a shadowed `now`
//! that records the store's fuel on each read; fuel is only the safety net, so a runner that never
//! reads the clock ends out of fuel instead of hanging. Skipped when the runner is not built; a
//! panic under `RESTACT_REQUIRE_JS=1` (the pattern of `js_runner_clock_poll.rs`).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![allow(clippy::disallowed_methods)] // test code compiles the runner directly (ADR-0119 D1 pins production code)
use std::path::PathBuf;
use std::sync::OnceLock;
use wasmtime::component::{Component, Linker, Val};
use wasmtime::{Config, Engine, Store, StoreContextMut, Trap};
use wasmtime_wasi::{ResourceTable, WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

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
    outcome: Outcome,
    reads: Vec<u64>,
    marker: Option<usize>,
}

struct Shared {
    engine: Engine,
    component: Component,
}

fn shared() -> Option<&'static Shared> {
    static S: OnceLock<Option<Shared>> = OnceLock::new();
    S.get_or_init(|| {
        let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
        let wasm = match std::fs::read(&p) {
            Ok(b) => b,
            Err(_) if std::env::var("RESTACT_REQUIRE_JS").as_deref() != Ok("1") => {
                eprintln!("skipping: js runner not built at {}", p.display());
                return None;
            }
            Err(e) => panic!("RESTACT_REQUIRE_JS=1 but js_runner.wasm unavailable: {e}"),
        };
        let mut cfg = Config::new();
        cfg.consume_fuel(true);
        let engine = Engine::new(&cfg).unwrap();
        let component = Component::new(&engine, &wasm).unwrap();
        Some(Shared { engine, component })
    })
    .as_ref()
}

fn run(sh: &Shared, script: &str, deadline_after_marker: Option<u64>) -> Run {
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
        .func_new("log", |mut c, _ty, _args, _res| {
            let st = c.data_mut();
            st.marker = Some(st.reads.len());
            Ok(())
        })
        .unwrap();
    linker.define_unknown_imports_as_traps(&sh.component).unwrap();

    let st = St {
        wasi: WasiCtxBuilder::new().build(),
        table: ResourceTable::new(),
        reads: Vec::new(),
        marker: None,
        deadline_after_marker,
    };
    let mut store = Store::new(&sh.engine, st);
    store.set_fuel(FUEL).unwrap();
    let instance = linker.instantiate(&mut store, &sh.component).expect("instantiate runner");
    let invoke = instance.get_func(&mut store, "invoke").expect("runner exports invoke");
    let mut frame = vec![0x52, 0x41, 0x01];
    frame.extend_from_slice(&(script.len() as u32).to_le_bytes());
    frame.extend_from_slice(script.as_bytes());
    let payload = Val::List(frame.into_iter().map(Val::U8).collect());
    let mut out = [Val::Bool(false)];
    let outcome = match invoke.call(&mut store, &[payload], &mut out) {
        Ok(()) => Outcome::Other("returned".into()),
        Err(e) if e.downcast_ref::<Deadline>().is_some() => Outcome::Deadline,
        Err(e) => match e.downcast_ref::<Trap>() {
            Some(Trap::OutOfFuel) => Outcome::OutOfFuel,
            _ => Outcome::Other(format!("{e:?}")),
        },
    };
    let st = store.into_data();
    Run { outcome, reads: st.reads, marker: st.marker }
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
    assert!(
        gap <= MAX_GAP_FUEL,
        "{name}: max gap {gap} fuel between clock reads exceeds {MAX_GAP_FUEL} ({} reads, {})",
        r.reads.len(),
        r.outcome
    );
    // An over-charging patch passes the bound above; the floor catches it.
    let gaps = steady_gaps(&r);
    assert!(
        gaps.len() >= MIN_STEADY_GAPS,
        "{name}: only {} steady-state gaps, too few to check the floor",
        gaps.len()
    );
    let low = gaps.iter().min().copied().unwrap_or(0);
    assert!(
        low >= MIN_FUEL_PER_TICK,
        "{name}: a gap of {low} fuel between clock reads is under the {MIN_FUEL_PER_TICK} floor \
         (legitimate builtin work is charged faster than interpreted work)"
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

macro_rules! hot_cases {
    ($($name:ident => $body:expr;)*) => {$(
        #[test]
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
    json_parse_in_a_loop => "var t = JSON.stringify(Array(200000).fill(1)); for (;;) { JSON.parse(t); }";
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
    // Controls: the interrupt handler already runs here, so these stay green.
    control_empty_loop => "for (;;) {}";
    control_arithmetic_loop => "var x = 0; for (;;) { x = (x * 31 + 7) | 0; }";
    control_regexp_backtracking => "for (;;) { /(a+)+$/.test('a'.repeat(40) + 'b'); }";
}

macro_rules! deadline_cases {
    ($($name:ident => $body:expr;)*) => {$(
        #[test]
        fn $name() { deadline(stringify!($name), $body); }
    )*};
}

deadline_cases! {
    deadline_ends_string_indexof_quadratic => "('a'.repeat(1 << 22)).indexOf('a'.repeat((1 << 21) - 1) + 'b');";
    deadline_ends_bigint_multiply => "var a = (1n << 480000n) - 1n; for (;;) { a * a; }";
    deadline_ends_arraylike_copywithin => "Array.prototype.copyWithin.call({ length: 2 ** 53 - 1 }, 0, 1);";
}
