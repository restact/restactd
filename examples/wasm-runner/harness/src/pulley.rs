//! Native Wasmtime engines that cross-compile for pulley32, for tests that hand the runner an
//! artifact it did not make: one with a different feature or tunable than the runner's own.
use wasmtime::{Config, Engine};

#[derive(Clone, Copy, Debug)]
pub enum Variant {
    /// The runner's settings as the plan lists them, with nothing changed.
    Baseline,
    /// The GC proposal on.
    Gc,
    /// A different memory guard size.
    GuardSize,
    /// Address maps on, which Wasmtime's compatibility check does not notice.
    AddressMap,
}

pub fn config(v: Variant) -> Config {
    let mut c = Config::new();
    c.wasm_component_model(true);
    c.target("pulley32").expect("pulley32 target");
    c.consume_fuel(true);
    c.epoch_interruption(false);
    c.signals_based_traps(false);
    c.memory_reservation(0);
    c.memory_guard_size(0);
    c.memory_reservation_for_growth(0);
    c.memory_init_cow(false);
    c.generate_address_map(false);
    c.wasm_gc(false);
    c.wasm_function_references(false);
    c.wasm_exceptions(false);
    c.wasm_wide_arithmetic(false);
    c.wasm_component_model_async(false);
    c.wasm_component_model_map(false);
    c.wasm_threads(false);
    match v {
        Variant::Baseline => {}
        Variant::Gc => {
            c.wasm_function_references(true);
            c.wasm_gc(true);
        }
        Variant::AddressMap => {
            c.generate_address_map(true);
        }
        Variant::GuardSize => {
            c.memory_guard_size(64 * 1024);
        }
    }
    c
}

/// `wasm` serialized for pulley32 under `v`.
pub fn artifact(wasm: &[u8], v: Variant) -> Vec<u8> {
    let engine = Engine::new(&config(v)).unwrap_or_else(|e| panic!("{v:?} engine: {e:#}"));
    engine
        .precompile_component(wasm)
        .unwrap_or_else(|e| panic!("{v:?} cross-compile: {e:#}"))
}
