//! Round trip for restactd#1257: compile in the compiler build's FRAME_VALIDATE, keep the
//! returned Pulley artifact, run it in the runtime-only build's FRAME_RUN; compare with direct.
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
    fn log(&mut self, _l: types::LogLevel, _m: String) {}
}
impl compose::Host for S {
    fn invoke(&mut self, verb: String, input: Vec<u8>) -> Result<Vec<u8>, types::InvocationError> {
        Ok(format!("called:{verb}:{}", String::from_utf8_lossy(&input)).into_bytes())
    }
}

fn frame(mode: u8, script: &[u8], input: &[u8]) -> Vec<u8> {
    let mut f = vec![0x52, 0x41, mode];
    f.extend_from_slice(&(script.len() as u32).to_le_bytes());
    f.extend_from_slice(script);
    f.extend_from_slice(input);
    f
}

fn call(engine: &Engine, linker: &Linker<S>, c: &Component, input: &[u8]) -> (Result<Vec<u8>, String>, f64) {
    let mut store = Store::new(engine, S { wasi: WasiCtxBuilder::new().build(), table: ResourceTable::new() });
    store.set_fuel(100_000_000_000).unwrap();
    let t = Instant::now();
    let r = PluginCompose::instantiate(&mut store, c, linker).and_then(|v| v.call_invoke(&mut store, &input.to_vec()));
    let ms = t.elapsed().as_secs_f64() * 1e3;
    let r = match r {
        Ok(Ok(b)) => Ok(b),
        Ok(Err(e)) => Err(format!("{}: {}", e.code, e.message.chars().take(80).collect::<String>())),
        Err(e) => Err(format!("trap: {}", format!("{e}").chars().take(80).collect::<String>())),
    };
    (r, ms)
}

fn show(r: &Result<Vec<u8>, String>) -> String {
    match r {
        Ok(b) => format!("ok {:?}", String::from_utf8_lossy(b).chars().take(50).collect::<String>()),
        Err(e) => format!("err {e}"),
    }
}

fn main() {
    let dir = std::env::args().nth(1).expect("spike dir");
    let mut cfg = Config::new();
    cfg.consume_fuel(true);
    let engine = Engine::new(&cfg).unwrap();
    let mut linker = Linker::<S>::new(&engine);
    wasmtime_wasi::p2::add_to_linker_sync(&mut linker).unwrap();
    PluginCompose::add_to_linker::<_, HasSelf<_>>(&mut linker, |s| s).unwrap();
    let compiler = Component::new(&engine, std::fs::read(format!("{dir}/wasm_runner.wasm")).unwrap()).unwrap();
    let runner = Component::new(&engine, std::fs::read(format!("{dir}/wasm_runner_rt.wasm")).unwrap()).unwrap();

    let fixtures: &[(&str, &[&[u8]])] = &[
        ("demo", &[b"count a b c", b"call x:y hello", b"grow 64", b"loop"]),
        ("word_count", &[b"the quick brown fox"]),
        ("netizen", &[b""]),
        ("js_runner", &[]),
    ];
    for (name, cases) in fixtures {
        let bytes = std::fs::read(format!("{dir}/{name}.wasm")).unwrap();
        let (art, ms) = call(&engine, &linker, &compiler, &frame(2, &bytes, b""));
        println!("== {name} ({} bytes): validate {ms:.1} ms -> {}", bytes.len(), match &art {
            Ok(a) => format!("artifact {} bytes", a.len()),
            Err(e) => format!("err {e}"),
        });
        let Ok(art) = art else { continue };
        std::fs::write(format!("{dir}/{name}.rt.pulley"), &art).unwrap();
        let direct = Component::new(&engine, &bytes).unwrap();
        for case in *cases {
            let (d, _) = call(&engine, &linker, &direct, case);
            let (r, ms) = call(&engine, &linker, &runner, &frame(1, &art, case));
            let same = if d == r { "same" } else { "DIFFERS" };
            println!("  {:<16} direct {:<40} | runner {:<40} {ms:>8.2} ms  {same}", String::from_utf8_lossy(case), show(&d), show(&r));
        }
    }
}
