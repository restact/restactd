//! Native baseline for restactd#1257: runs demo.wasm directly (as restactd does:
//! Wasmtime 50, Cranelift native, fuel) and through wasm_runner.wasm, and times both.
use std::time::Instant;
use wasmtime::component::{bindgen, Component, HasSelf, Linker, ResourceTable};
use wasmtime::{Config, Engine, Store};
use wasmtime_wasi::{WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

bindgen!({ path: "../../../../wit", world: "rest-act:plugin/plugin-compose" });
use rest_act::plugin::{compose, host, types};

struct S {
    wasi: WasiCtx,
    table: ResourceTable,
}
impl WasiView for S {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView { ctx: &mut self.wasi, table: &mut self.table }
    }
}
impl types::Host for S {}
impl host::Host for S {
    fn log(&mut self, _l: types::LogLevel, m: String) {
        eprintln!("  [log] {m}");
    }
}
impl compose::Host for S {
    fn invoke(&mut self, verb: String, input: Vec<u8>) -> Result<Vec<u8>, types::InvocationError> {
        Ok(format!("called:{verb}:{}", String::from_utf8_lossy(&input)).into_bytes())
    }
}

const FUEL: u64 = 100_000_000_000; // restactd DEFAULT_MAX_VERB_FUEL

fn frame(mode: u8, script: &[u8], input: &[u8]) -> Vec<u8> {
    let mut f = vec![0x52, 0x41, mode];
    f.extend_from_slice(&(script.len() as u32).to_le_bytes());
    f.extend_from_slice(script);
    f.extend_from_slice(input);
    f
}

fn call(engine: &Engine, linker: &Linker<S>, c: &Component, input: &[u8]) -> (String, f64, u64) {
    let mut store = Store::new(engine, S { wasi: WasiCtxBuilder::new().build(), table: ResourceTable::new() });
    store.set_fuel(FUEL).unwrap();
    let t = Instant::now();
    let r = PluginCompose::instantiate(&mut store, c, linker).and_then(|v| v.call_invoke(&mut store, &input.to_vec()));
    let ms = t.elapsed().as_secs_f64() * 1e3;
    let used = FUEL - store.get_fuel().unwrap();
    let out = match r {
        Ok(Ok(b)) => format!("ok {:?}", String::from_utf8_lossy(&b)),
        Ok(Err(e)) => format!("err {}: {}", e.code, e.message.chars().take(100).collect::<String>()),
        Err(e) => format!("trap {}", format!("{e}").chars().take(100).collect::<String>()),
    };
    (out, ms, used)
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn main() {
    let dir = std::env::args().nth(1).expect("spike dir");
    let demo = std::fs::read(format!("{dir}/demo.wasm")).unwrap();
    let evil = std::fs::read(format!("{dir}/evil.wasm")).unwrap();
    let runner_bytes = std::fs::read(format!("{dir}/wasm_runner.wasm")).unwrap();

    let mut cfg = Config::new();
    cfg.consume_fuel(true);
    let engine = Engine::new(&cfg).unwrap();
    let mut linker = Linker::<S>::new(&engine);
    wasmtime_wasi::p2::add_to_linker_sync(&mut linker).unwrap();
    PluginCompose::add_to_linker::<_, HasSelf<_>>(&mut linker, |s| s).unwrap();

    let t = Instant::now();
    let demo_c = Component::new(&engine, &demo).unwrap();
    println!("compile demo.wasm natively (cranelift): {:.1} ms", t.elapsed().as_secs_f64() * 1e3);
    let t = Instant::now();
    let runner = Component::new(&engine, &runner_bytes).unwrap();
    println!("compile wasm_runner.wasm natively: {:.1} ms", t.elapsed().as_secs_f64() * 1e3);

    let cases: &[&[u8]] = &[b"count a b c", b"echo hi", b"log hi", b"call x:y hello", b"burn 1000000", b"grow 8", b"grow 64", b"loop"];
    println!("\n{:<16} | {:<40} | {:>9} | {:<40} | {:>9} | {:>14}", "case", "direct", "ms", "via runner", "ms", "runner fuel");
    for case in cases {
        let n = if *case == b"loop" { 1 } else { 5 };
        let (mut d_out, mut r_out, mut d_ms, mut r_ms, mut r_fuel) = (String::new(), String::new(), vec![], vec![], 0);
        for _ in 0..n {
            let (o, ms, _) = call(&engine, &linker, &demo_c, case);
            d_out = o;
            d_ms.push(ms);
            let (o, ms, f) = call(&engine, &linker, &runner, &frame(1, &demo, case));
            r_out = o;
            r_ms.push(ms);
            r_fuel = f;
        }
        println!(
            "{:<16} | {:<40} | {:>9.2} | {:<40} | {:>9.2} | {:>14}",
            String::from_utf8_lossy(case),
            d_out.chars().take(40).collect::<String>(),
            median(d_ms),
            r_out.chars().take(40).collect::<String>(),
            median(r_ms),
            r_fuel
        );
    }
    for (name, bytes) in [("validate demo", &demo), ("validate evil", &evil)] {
        let (o, ms, f) = call(&engine, &linker, &runner, &frame(2, bytes, b""));
        println!("{name}: {o} ({ms:.1} ms, outer fuel {f})");
    }

    // Runtime-only variant: precompile demo.wasm to a Pulley artifact here (the trusted side),
    // with the runner's engine settings, and feed that artifact in the frame.
    let Some(rt_path) = std::env::args().nth(2) else { return };
    // Built by ../precompile, whose wasmtime feature set matches the runner's.
    let artifact = std::fs::read(format!("{dir}/demo.pulley")).unwrap();
    println!("\npulley32 artifact: {} bytes", artifact.len());
    let t = Instant::now();
    let rt = Component::new(&engine, &std::fs::read(rt_path).unwrap()).unwrap();
    println!("compile runtime-only runner natively: {:.1} ms", t.elapsed().as_secs_f64() * 1e3);
    for case in [&b"count a b c"[..], b"call x:y hello", b"burn 1000000", b"grow 64", b"loop"] {
        let n = if case == b"loop" { 1 } else { 5 };
        let (mut out, mut ms, mut fuel) = (String::new(), vec![], 0);
        for _ in 0..n {
            let (o, m, f) = call(&engine, &linker, &rt, &frame(1, &artifact, case));
            out = o;
            ms.push(m);
            fuel = f;
        }
        println!("rt {:<16} | {:<45} | {:>8.2} ms | outer fuel {fuel}", String::from_utf8_lossy(case), out.chars().take(45).collect::<String>(), median(ms));
    }
    let (o, ms, _) = call(&engine, &linker, &rt, &frame(2, &artifact, b""));
    println!("rt validate artifact: {o} ({ms:.2} ms)");
}
