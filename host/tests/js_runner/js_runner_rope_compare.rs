//! A rope comparison a caller can reach through DATA: a benign verb denies a banned value with `input == banned`,
//! and the hostile input is the banned value padded into a rope (a right operand over 512 characters). Runs the real
//! js_runner.wasm under wasmtime, so it sees the wasm32 build of the engine. Skipped when the runner is not built; a
//! panic under RESTACT_REQUIRE_JS=1 (restact/restactd#2118).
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

/// A deny check on a loose comparison; the input is built into a rope inside the verb, as a caller's data would be
/// by any ordinary `+`.
const VERB: &str = r##"
function invoke(input) {
    var banned = "x".concat("a".repeat(600));
    var data = JSON.parse(input);
    var candidate = data.prefix + data.tail;
    if (candidate == banned) return "denied";
    return "allowed";
}
"##;

/// The same check where the compared string is flat, so a red above means the rope path and not the verb.
const FLAT_VERB: &str = r##"
function invoke(input) {
    var banned = "x".concat("a".repeat(600));
    var data = JSON.parse(input);
    var candidate = data.prefix.concat(data.tail);
    if (candidate == banned) return "denied";
    return "allowed";
}
"##;

fn input(tail_len: usize) -> String {
    format!("{{\"prefix\":\"x\",\"tail\":\"{}\"}}", "a".repeat(tail_len))
}

fn a_banned_value_built_as_a_rope_over_512_characters_is_denied() {
    let Some(wasm) = runner() else { return };
    assert_eq!(
        call(&wasm, VERB, &input(600)),
        Answer::Ok("denied".to_string()),
        "the rope equals the banned value; \"allowed\" is a deny check that a long input walks past"
    );
}

fn the_same_check_on_a_flat_string_denies() {
    let Some(wasm) = runner() else { return };
    assert_eq!(call(&wasm, FLAT_VERB, &input(600)), Answer::Ok("denied".to_string()));
}

fn a_different_value_is_still_allowed() {
    let Some(wasm) = runner() else { return };
    assert_eq!(call(&wasm, VERB, &input(599)), Answer::Ok("allowed".to_string()));
}

#[test]
fn js_runner_rope_compare_batch_01() {
    batch!(
        a_banned_value_built_as_a_rope_over_512_characters_is_denied,
        the_same_check_on_a_flat_string_denies,
        a_different_value_is_still_allowed,
    );
}
