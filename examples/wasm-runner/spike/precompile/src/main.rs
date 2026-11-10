//! Precompile a component to the runtime-only wasm-runner's Pulley artifact format.
//! Built with the runner's exact wasmtime features so the artifact's feature set matches.
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let mut c = wasmtime::Config::new();
    c.target("pulley32").unwrap();
    c.consume_fuel(true);
    c.signals_based_traps(false);
    c.memory_reservation(0);
    c.memory_guard_size(0);
    c.memory_reservation_for_growth(0);
    c.memory_init_cow(false);
    let e = wasmtime::Engine::new(&c).unwrap();
    let t = std::time::Instant::now();
    let out = e.precompile_component(&std::fs::read(&a[1]).unwrap()).unwrap();
    eprintln!("precompile: {:.1} ms, {} bytes", t.elapsed().as_secs_f64() * 1e3, out.len());
    std::fs::write(&a[2], out).unwrap();
}
