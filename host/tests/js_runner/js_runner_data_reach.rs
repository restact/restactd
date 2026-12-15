//! A QuickJS bug a caller can reach through DATA: a benign verb, built from ordinary APIs, takes a long string
//! from its input and uses a slice of it as a property key and a Symbol description. The hostile part is the
//! input. Runs the real js_runner.wasm under wasmtime, so it sees the wasm32 build of the engine. Skipped when
//! the runner is not built; a panic under RESTACT_REQUIRE_JS=1 (restact/restactd#1880).
use std::path::PathBuf;
use wasmtime::component::{Component, Linker, Val};
use wasmtime::{Config, Engine, Store};
use wasmtime_wasi::{ResourceTable, WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

const FUEL: u64 = 10_000_000_000;

struct St {
    wasi: WasiCtx,
    table: ResourceTable,
}
impl WasiView for St {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView { ctx: &mut self.wasi, table: &mut self.table }
    }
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
        Err(e) => panic!("RESTACT_REQUIRE_JS=1 but {} is unreadable: {e}", p.display()),
    }
}

/// What the runner answered for one verb call: the returned text, or the error code and message, or a trap.
#[derive(Debug, PartialEq, Eq)]
enum Answer {
    Ok(String),
    Err(String),
    Trap(String),
}

fn call(wasm: &[u8], script: &str, input: &str) -> Answer {
    let mut cfg = Config::new();
    // nextest runs each test in its own process, so a parallel compile per process oversubscribes the CPUs (#1967).
    cfg.parallel_compilation(false);
    cfg.consume_fuel(true);
    let engine = Engine::new(&cfg).unwrap();
    let component = Component::new(&engine, wasm).unwrap();
    let mut linker = Linker::<St>::new(&engine);
    wasmtime_wasi::p2::add_to_linker_sync(&mut linker).unwrap();
    linker.define_unknown_imports_as_traps(&component).unwrap();
    let st = St { wasi: WasiCtxBuilder::new().build(), table: ResourceTable::new() };
    let mut store = Store::new(&engine, st);
    store.set_fuel(FUEL).unwrap();
    let instance = linker.instantiate(&mut store, &component).expect("instantiate runner");
    let invoke = instance.get_func(&mut store, "invoke").expect("runner exports invoke");
    let mut frame = vec![0x52, 0x41, 0x01];
    frame.extend_from_slice(&(script.len() as u32).to_le_bytes());
    frame.extend_from_slice(script.as_bytes());
    frame.extend_from_slice(input.as_bytes());
    let payload = Val::List(frame.into_iter().map(Val::U8).collect());
    let mut out = [Val::Bool(false)];
    if let Err(e) = invoke.call(&mut store, &[payload], &mut out) {
        return Answer::Trap(format!("{e:#}"));
    }
    match &out[0] {
        Val::Result(Ok(Some(v))) => match &**v {
            Val::List(items) => {
                let bytes: Vec<u8> = items.iter().map(|b| if let Val::U8(b) = b { *b } else { 0 }).collect();
                Answer::Ok(String::from_utf8_lossy(&bytes).into_owned())
            }
            other => Answer::Err(format!("unexpected ok payload {other:?}")),
        },
        other => Answer::Err(format!("{other:?}")),
    }
}

/// A word-key tally that truncates each key to 2000 characters, then labels the key with a Symbol.
const VERB: &str = r##"
function invoke(input) {
    var text = JSON.parse(input).text;
    var key = text.substring(0, 2000);
    var seen = {};
    seen[key] = 1;
    var label = Symbol(key).description;
    return String(parseFloat(label));
}
"##;

fn long_text() -> String {
    format!("{}1{}", "0".repeat(1999), "7".repeat(1000))
}

// ports TelegramMessenger/quickjs@bd35e59: the interned slice's atom reads the parent string past the slice
fn a_long_input_string_used_as_a_key_and_a_symbol_description_reads_only_the_slice() {
    let Some(wasm) = runner() else { return };
    let input = format!("{{\"text\":\"{}\"}}", long_text());
    assert_eq!(
        call(&wasm, VERB, &input),
        Answer::Ok("1".to_string()),
        "parseFloat of the 2000-character description is 1; a different value is a read past the slice"
    );
}

/// The same verb on an input that does not trip the bug, so a red above means the engine and not the harness.
fn the_same_verb_on_a_short_input_answers_normally() {
    let Some(wasm) = runner() else { return };
    let input = "{\"text\":\"0001\"}";
    assert_eq!(call(&wasm, VERB, input), Answer::Ok("1".to_string()));
}

#[test]
fn js_runner_data_reach_batch_01() {
    batch!(
        a_long_input_string_used_as_a_key_and_a_symbol_description_reads_only_the_slice,
        the_same_verb_on_a_short_input_answers_normally,
    );
}
