//! The JS runner's builtins must answer byte-for-byte what they answered before any change to how they
//! poll the interrupt (ADR-0182). Each `tests/data/quickjs-differential/*.js` case runs on the real
//! `js_runner.wasm` and its output is compared with the `.golden` beside it, recorded from the runner
//! before the QuickJS patch series. `UPDATE=1` rewrites the goldens, and only from an unpatched runner.
//! Skipped when the runner is not built; a panic under `RESTACT_REQUIRE_JS=1` (the pattern of
//! `js_runner_builtin_deadline.rs`).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![allow(clippy::disallowed_methods)] // test code compiles the runner directly (ADR-0119 D1 pins production code)
use std::path::{Path, PathBuf};
use wasmtime::component::{Component, Linker, Val};
use wasmtime::{Config, Engine, Store, StoreContextMut};
use wasmtime_wasi::{ResourceTable, WasiCtx, WasiCtxView, WasiView};

mod js_runner_support;
use js_runner_support::pinned_wasi;

/// Safety-net fuel, far above what the corpus needs.
const FUEL: u64 = 100_000_000_000;

struct St {
    wasi: WasiCtx,
    table: ResourceTable,
}
impl WasiView for St {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView { ctx: &mut self.wasi, table: &mut self.table }
    }
}

fn data_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/quickjs-differential")
}

/// The case's answer: `ok\t<text>`, or `err\t<code>` for a runner error.
fn run_case(engine: &Engine, component: &Component, script: &str) -> String {
    let mut linker = Linker::<St>::new(engine);
    wasmtime_wasi::p2::add_to_linker_sync(&mut linker).unwrap();
    linker.allow_shadowing(true);
    linker
        .instance("wasi:clocks/monotonic-clock@0.2.12")
        .unwrap()
        .func_wrap("now", |_: StoreContextMut<'_, St>, (): ()| -> wasmtime::Result<(u64,)> { Ok((0,)) })
        .unwrap();
    linker.allow_shadowing(false);
    linker.define_unknown_imports_as_traps(component).unwrap();
    let st = St { wasi: pinned_wasi().build(), table: ResourceTable::new() };
    let mut store = Store::new(engine, st);
    store.set_fuel(FUEL).unwrap();
    let instance = linker.instantiate(&mut store, component).expect("instantiate runner");
    let invoke = instance.get_func(&mut store, "invoke").expect("runner exports invoke");
    let mut frame = vec![0x52, 0x41, 0x01];
    frame.extend_from_slice(&(script.len() as u32).to_le_bytes());
    frame.extend_from_slice(script.as_bytes());
    let payload = Val::List(frame.into_iter().map(Val::U8).collect());
    let mut out = [Val::Bool(false)];
    if let Err(e) = invoke.call(&mut store, &[payload], &mut out) {
        return format!("trap\t{e:#}");
    }
    match &out[0] {
        Val::Result(Ok(Some(b))) => match &**b {
            Val::List(l) => {
                let bytes: Vec<u8> = l.iter().map(|v| if let Val::U8(x) = v { *x } else { 0 }).collect();
                format!("ok\t{}", String::from_utf8_lossy(&bytes))
            }
            other => format!("ok\t{other:?}"),
        },
        other => format!("err\t{other:?}"),
    }
}

#[test]
fn builtin_results_match_the_recorded_goldens() {
    // `make quickjs-differential` points this at the pristine and the patched build in turn.
    let p = std::env::var_os("QUICKJS_DIFFERENTIAL_WASM").map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm")
    });
    let wasm = match std::fs::read(&p) {
        Ok(b) => b,
        Err(_) if std::env::var("RESTACT_REQUIRE_JS").as_deref() != Ok("1") => {
            eprintln!("skipping: js runner not built at {}", p.display());
            return;
        }
        Err(e) => panic!("RESTACT_REQUIRE_JS=1 but js_runner.wasm unavailable: {e}"),
    };
    let mut cfg = Config::new();
    // nextest runs each test in its own process, so a parallel compile per process oversubscribes the CPUs (#1967).
    cfg.parallel_compilation(false);
    cfg.consume_fuel(true);
    let engine = Engine::new(&cfg).unwrap();
    let component = Component::new(&engine, &wasm).unwrap();

    let prelude = std::fs::read_to_string(data_dir().join("_prelude.js")).unwrap();
    let mut cases: Vec<PathBuf> = std::fs::read_dir(data_dir())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.extension().is_some_and(|x| x == "js") && !p.file_name().unwrap().to_string_lossy().starts_with('_')
        })
        .collect();
    cases.sort();
    assert!(cases.len() >= 7, "the corpus lost cases: {cases:?}");

    let update = std::env::var("UPDATE").as_deref() == Ok("1");
    let mut failures = Vec::new();
    for case in &cases {
        let name = case.file_stem().unwrap().to_string_lossy().into_owned();
        let script = format!("{prelude}\n{}", std::fs::read_to_string(case).unwrap());
        let got = run_case(&engine, &component, &script);
        assert!(
            got.starts_with("ok\t"),
            "{name}: the case must run to completion, got: {}",
            &got[..got.len().min(300)]
        );
        assert!(got.lines().count() >= 20, "{name}: the case logged too few lines to mean anything");
        let golden = case.with_extension("golden");
        if update {
            std::fs::write(&golden, &got).unwrap();
            continue;
        }
        let want = std::fs::read_to_string(&golden)
            .unwrap_or_else(|_| panic!("{name}: no golden; record one with UPDATE=1 on an unpatched runner"));
        if got != want {
            let first = got
                .lines()
                .zip(want.lines())
                .position(|(g, w)| g != w)
                .unwrap_or_else(|| got.lines().count().min(want.lines().count()));
            failures.push(format!(
                "{name}: differs from its golden at line {}:\n  got:  {}\n  want: {}",
                first + 1,
                got.lines().nth(first).unwrap_or("<missing>"),
                want.lines().nth(first).unwrap_or("<missing>")
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
