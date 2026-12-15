//! The JS runner reads the monotonic clock from its interrupt handler, so a host that meters no
//! fuel (an in-process jco driver) can stop a runaway script at its deadline by trapping in its
//! clock import. The real `js_runner.wasm` runs under wasmtime with a counting clock that models
//! that host: its `now` ends the instance (epoch trap) once a chosen number of reads has happened.
//! Fuel is only the test's safety net, so a runner that never reads the clock fails by running
//! out of it instead of hanging. Skipped when the runner is not built; a panic under
//! `RESTACT_REQUIRE_JS=1`.
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use wasmtime::component::{Component, Linker, Val};
use wasmtime::{Config, Engine, Store, Trap};
use wasmtime_wasi::{HostMonotonicClock, ResourceTable, WasiCtx, WasiCtxView, WasiView};

use crate::js_runner_support;
use js_runner_support::pinned_wasi;

const LOOPS: [(&str, &str); 2] = [
    ("empty for(;;)", "function invoke(i){ for(;;){} }"),
    ("arithmetic loop", "function invoke(i){ var x = 0; for(;;){ x = (x * 31 + 7) | 0; } }"),
];

/// Test fuel: far below what the runner's tick cap would burn, far above what a clock read on
/// every tick needs to stop the script.
const FUEL: u64 = 1_000_000_000;
/// A clock read must stop the script within this much fuel of the read. Measured with a read on
/// every handler call: 0.5M fuel (empty loop) and 7.8M (arithmetic loop, under a millisecond). The
/// bound is the arithmetic gap plus 28%, so a read on every second handler call or a dropped read fails.
const MAX_GAP_FUEL: u64 = 10_000_000;

struct St {
    wasi: WasiCtx,
    table: ResourceTable,
}
impl WasiView for St {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView { ctx: &mut self.wasi, table: &mut self.table }
    }
}

/// Counts reads; on read number `trap_at` it ends the instance at its next epoch check, as a
/// deadline-enforcing host's clock import would. `None` never ends it.
struct CountingClock {
    reads: Arc<AtomicU64>,
    trap_at: Option<u64>,
    engine: Engine,
}
impl HostMonotonicClock for CountingClock {
    fn resolution(&self) -> u64 {
        1
    }
    fn now(&self) -> u64 {
        let n = self.reads.fetch_add(1, Ordering::SeqCst) + 1;
        if Some(n) == self.trap_at {
            self.engine.increment_epoch();
        }
        n
    }
}

enum Outcome {
    /// Ended by the clock's epoch trap.
    Deadline,
    /// Ran out of the test's fuel: nothing stopped it.
    OutOfFuel,
}
struct Run {
    outcome: Outcome,
    reads: u64,
    fuel_used: u64,
}

fn runner() -> Option<Vec<u8>> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    match std::fs::read(&p) {
        Ok(b) => Some(b),
        Err(_) if std::env::var("RESTACT_REQUIRE_JS").as_deref() != Ok("1") => {
            eprintln!("skipping: js runner not built at {}", p.display());
            None
        }
        Err(e) => panic!("RESTACT_REQUIRE_JS=1 but js_runner.wasm unavailable: {e}"),
    }
}

fn run(wasm: &[u8], script: &str, trap_at: Option<u64>) -> Run {
    let mut cfg = Config::new();
    // nextest runs each test in its own process, so a parallel compile per process oversubscribes the CPUs (#1967).
    cfg.parallel_compilation(false);
    cfg.consume_fuel(true).epoch_interruption(true);
    let engine = Engine::new(&cfg).unwrap();
    let component = Component::new(&engine, wasm).unwrap();
    let mut linker = Linker::<St>::new(&engine);
    wasmtime_wasi::p2::add_to_linker_sync(&mut linker).unwrap();
    // Host capabilities (log, compose, object, ...) are never reached by these scripts.
    linker.define_unknown_imports_as_traps(&component).unwrap();

    let reads = Arc::new(AtomicU64::new(0));
    let wasi = pinned_wasi()
        .monotonic_clock(CountingClock { reads: reads.clone(), trap_at, engine: engine.clone() })
        .build();
    let mut store = Store::new(&engine, St { wasi, table: ResourceTable::new() });
    store.set_fuel(FUEL).unwrap();
    store.set_epoch_deadline(1);

    let instance = linker.instantiate(&mut store, &component).expect("instantiate runner");
    let invoke = instance.get_func(&mut store, "invoke").expect("runner exports invoke");
    let mut frame = vec![0x52, 0x41, 0x01];
    frame.extend_from_slice(&(script.len() as u32).to_le_bytes());
    frame.extend_from_slice(script.as_bytes());
    let payload = Val::List(frame.into_iter().map(Val::U8).collect());
    let mut out = [Val::Bool(false)];
    let err = invoke
        .call(&mut store, &[payload], &mut out)
        .expect_err("a script that never returns must be ended by the host");
    let outcome = match err.downcast_ref::<Trap>() {
        Some(Trap::Interrupt) => Outcome::Deadline,
        Some(Trap::OutOfFuel) => Outcome::OutOfFuel,
        other => panic!("unexpected trap {other:?}: {err:?}"),
    };
    Run { outcome, reads: reads.load(Ordering::SeqCst), fuel_used: FUEL - store.get_fuel().unwrap() }
}

fn a_deadline_trap_in_the_clock_import_ends_a_runaway_loop() {
    let Some(wasm) = runner() else { return };
    for (name, script) in LOOPS {
        let r = run(&wasm, script, Some(3));
        assert!(
            matches!(r.outcome, Outcome::Deadline),
            "{name}: the clock trap must end the loop (clock reads seen: {}, fuel used: {})",
            r.reads,
            r.fuel_used
        );
        assert!(r.fuel_used < FUEL / 2, "{name}: ended at the deadline, well before the safety net");
    }
}

fn a_clock_that_never_traps_leaves_the_loop_to_its_other_bounds() {
    let Some(wasm) = runner() else { return };
    for (name, script) in LOOPS {
        let r = run(&wasm, script, None);
        assert!(
            matches!(r.outcome, Outcome::OutOfFuel),
            "{name}: reading the clock must not itself end a script"
        );
    }
}

/// The fuel between consecutive clock reads, measured as the difference between the fuel used when
/// the instance is ended at read k and at read k+1. A larger N, or a dropped read, fails it.
fn the_gap_between_clock_reads_is_bounded() {
    let Some(wasm) = runner() else { return };
    for (name, script) in LOOPS {
        let used: Vec<Run> = (2..=6).map(|k| run(&wasm, script, Some(k))).collect();
        for (k, r) in used.iter().enumerate() {
            assert!(
                matches!(r.outcome, Outcome::Deadline),
                "{name}: ending the instance at read {} did not stop it (reads seen: {})",
                k + 2,
                r.reads
            );
        }
        for w in used.windows(2) {
            let gap = w[1].fuel_used - w[0].fuel_used;
            assert!(
                gap <= MAX_GAP_FUEL,
                "{name}: {gap} fuel between two clock reads exceeds {MAX_GAP_FUEL}"
            );
            assert!(gap > 0, "{name}: consecutive reads cannot cost no fuel");
        }
    }
}

#[test]
fn js_runner_clock_poll_batch_01() {
    batch!(
        a_deadline_trap_in_the_clock_import_ends_a_runaway_loop,
        a_clock_that_never_traps_leaves_the_loop_to_its_other_bounds,
        the_gap_between_clock_reads_is_bounded,
    );
}
