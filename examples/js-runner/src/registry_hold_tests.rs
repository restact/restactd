//! The runner keeps every `FinalizationRegistry` target alive until the call ends (see `install_finalization_registry`) and
//! otherwise leaves the registry as the engine has it.

use super::{run_mode, MAX_INTERRUPT_TICKS, SCRIPT_HEAP_BYTES};

/// Runs `body` as an `invoke` and returns what it returned, or the error text.
fn call(body: &str) -> String {
    let script = format!("function invoke(i) {{ {body} }}");
    match run_mode(script.as_bytes(), b"", MAX_INTERRUPT_TICKS, SCRIPT_HEAP_BYTES, false) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) => format!("error:{}:{}", e.code, e.message),
    }
}

#[test]
fn register_keeps_its_shape() {
    let got = call(
        "var d = Object.getOwnPropertyDescriptor(FinalizationRegistry.prototype, 'register'); \
         return [typeof d.value, d.value.name, d.value.length, d.writable, d.enumerable, d.configurable].join();",
    );
    assert_eq!(got, "function,register,2,true,false,true");
}

#[test]
fn arguments_are_checked_by_the_engine() {
    let cases = [
        ("new FinalizationRegistry(function () {}).register(1, 'h')", "TypeError"),
        ("var o = {}; new FinalizationRegistry(function () {}).register(o, o)", "TypeError"),
        ("new FinalizationRegistry(function () {}).register({}, 'h', 1)", "TypeError"),
        ("FinalizationRegistry.prototype.register.call({}, {}, 'h')", "TypeError"),
        ("new FinalizationRegistry(function () {}).register()", "TypeError"),
    ];
    for (expr, want) in cases {
        let got = call(&format!("try {{ {expr}; return 'no throw'; }} catch (e) {{ return e.name; }}"));
        assert_eq!(got, want, "{expr}");
    }
}

#[test]
fn register_and_unregister_return_what_the_language_returns() {
    let got = call(
        "var r = new FinalizationRegistry(function () {}); var t = {}, tok = {}, sym = Symbol('s'); \
         var a = r.register(t, 'held', tok); var b = r.register({}, undefined, sym); var c = r.register(r, 1); \
         return [a, b, c, r.unregister(tok), r.unregister(tok), r.unregister(sym), r.unregister({})].join();",
    );
    assert_eq!(got, ",,,true,false,true,false");
}

#[test]
fn a_registered_target_the_script_drops_stays_alive_for_the_call() {
    let got = call(
        "var r = new FinalizationRegistry(function () {}); var w; \
         (function () { var t = {}; w = new WeakRef(t); r.register(t, 'h'); })(); \
         for (var k = 0; k < 2000; k++) { var a = {}; a.self = a; } return String(w.deref() !== undefined);",
    );
    assert_eq!(got, "true");
}

#[test]
fn an_accessor_on_array_prototype_cannot_take_the_target() {
    let got = call(
        "Object.defineProperty(Array.prototype, 0, { set() {}, configurable: true }); \
         Object.defineProperty(Array.prototype, 1, { set() {}, configurable: true }); \
         var r = new FinalizationRegistry(function () { while (true) {} }); var w; \
         (function () { var t = {}; w = new WeakRef(t); r.register(t, 'h'); })(); \
         for (var k = 0; k < 2000; k++) { var a = {}; a.self = a; } return String(w.deref() !== undefined);",
    );
    assert_eq!(got, "true");
}
