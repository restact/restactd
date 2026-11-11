//! Where restactd refuses a component at deploy, the runner's VALIDATE refuses it with the same
//! code: the proposals ADR-0082 pins off, the pool's per-module limits, and an import the host's
//! linker cannot satisfy. Every case first shows restactd's own side refuses, so a case that stops
//! reaching the refusal fails here instead of passing on a runner that accepts everything.
use wasm_runner_harness::direct::Direct;
use wasm_runner_harness::fixtures::{self, core_verb, globals_component, INVOKE_FIELDS};
use wasm_runner_harness::{Doubles, Pair};

fn restactd(wasm: &[u8]) -> Option<(String, String)> {
    Direct::get().precheck(wasm).err().map(|e| (e.code, e.message))
}

fn runner(wasm: &[u8]) -> Option<(String, String)> {
    Pair::get().validate(wasm).err().map(|e| (e.code, e.message))
}

/// Both sides refuse with `code`; returns the runner's message.
fn both_refuse(label: &str, wasm: &[u8], code: &str) -> String {
    let d = restactd(wasm).unwrap_or_else(|| panic!("{label}: restactd accepted it, so this case proves nothing"));
    assert_eq!(d.0, code, "{label}: restactd answered {}: {}", d.0, d.1);
    let r = runner(wasm).unwrap_or_else(|| panic!("{label}: the runner's VALIDATE accepted a component restactd refuses ({code})"));
    assert_eq!(r.0, code, "{label}: the runner answered {}: {}", r.0, r.1);
    r.1
}

fn both_accept(label: &str, wasm: &[u8]) {
    assert_eq!(restactd(wasm), None, "{label}: restactd refused the control");
    assert_eq!(runner(wasm), None, "{label}: the runner refused a component restactd accepts");
}

/// A component whose one lifted `invoke` is trivial and which also carries an uninstantiated
/// core module holding `module_body`.
fn with_module(module_body: &str) -> Vec<u8> {
    fixtures::wat(&format!("(component (core module $x {module_body}) {INVOKE_FIELDS})"))
}

#[test]
fn a_verb_using_function_references_is_refused_like_restactd() {
    let wasm = core_verb(
        "(type $t (func (result i32))) (func $seven (type $t) i32.const 7) (elem declare func $seven)",
        "(drop (call_ref $t (ref.func $seven))) i32.const 0",
    );
    both_refuse("call_ref", &wasm, "invalid-component");
    let wasm = with_module("(type $t (func)) (func $f (type $t)) (table 1 (ref null $t)) (elem declare func $f)");
    both_refuse("typed function reference table", &wasm, "invalid-component");
}

#[test]
fn a_verb_using_exceptions_is_refused_like_restactd() {
    let wasm = with_module("(tag $e) (func (block $b (try_table (catch_all $b) (throw $e))))");
    both_refuse("exceptions", &wasm, "invalid-component");
}

#[test]
fn a_verb_using_wide_arithmetic_is_refused_like_restactd() {
    let wasm = core_verb("", "i64.const 0 i64.const 0 i64.const 0 i64.const 0 i64.add128 drop drop i32.const 0");
    both_refuse("wide arithmetic", &wasm, "invalid-component");
}

#[test]
fn a_verb_using_threads_is_refused_like_restactd() {
    both_refuse("shared memory", &with_module("(memory 1 1 shared)"), "invalid-component");
    let atomics = core_verb("", "(drop (i32.atomic.load (i32.const 0))) i32.const 0");
    both_refuse("atomics", &atomics, "invalid-component");
}

#[test]
fn a_component_using_component_model_async_is_refused_like_restactd() {
    // backpressure is a component-model async builtin; without the proposal it does not validate.
    let wasm = fixtures::wat(&format!("(component (core func $bp (canon backpressure.inc)) {INVOKE_FIELDS})"));
    both_refuse("component-model async builtin", &wasm, "invalid-component");
}

#[test]
fn a_module_with_two_tables_is_refused_like_restactd() {
    let wasm = core_verb("(table 1 funcref) (table 1 funcref)", "i32.const 0");
    both_refuse("two tables", &wasm, "invalid-component");
}

/// The runner's own two-memory refusal: the compiler build's native tests cannot reach it, because a
/// pulley32 component does not load on a 64-bit host, so this case pins it.
#[test]
fn a_module_with_two_memories_is_refused_like_restactd() {
    both_refuse("two memories", &core_verb("(memory 1)", "i32.const 0"), "invalid-component");
}

#[test]
fn a_core_instance_over_one_mib_is_refused_like_restactd() {
    // 100,000 globals are about 1.6 MB of instance state; 50,000 are 0.8 MB and fit.
    both_accept("50k globals, one instance", &globals_component(50_000, 1));
    let msg = both_refuse("100k globals, one instance", &globals_component(100_000, 1), "invalid-component");
    assert!(!msg.is_empty());
}

#[test]
fn a_component_whose_instances_total_over_one_mib_is_refused_like_restactd() {
    // Each instance is under the per-instance limit; together they are not.
    both_refuse("50k globals, three instances", &globals_component(50_000, 3), "invalid-component");
}

#[test]
fn a_module_that_imports_one_memory_and_defines_one_is_accepted_like_restactd() {
    // The pool counts defined memories only, and nothing instantiates this module.
    both_accept("imported and defined memory", &with_module(r#"(import "a" "m" (memory 1)) (memory 1)"#));
}

#[test]
fn an_unknown_member_or_version_of_a_host_interface_is_refused_naming_the_instance() {
    let cases = [
        ("an extra function on host", r#"(import "rest-act:plugin/host@0.1.0" (instance (export "secret" (func))))"#, "rest-act:plugin/host@0.1.0"),
        ("another version of host", r#"(import "rest-act:plugin/host@0.2.0" (instance (export "log" (func))))"#, "rest-act:plugin/host@0.2.0"),
        ("an unknown function on object", r#"(import "rest-act:plugin/object@0.1.0" (instance (export "nonexistent" (func))))"#, "rest-act:plugin/object@0.1.0"),
    ];
    for (label, import, instance) in cases {
        let msg = both_refuse(label, &fixtures::verb_component(import), "disallowed-import");
        assert!(msg.contains(instance), "{label}: the message does not name {instance}: {msg}");
    }
    // The control: the same shape with the member the host does have, `log` taking its log-level enum.
    both_accept(
        "host with its real member",
        &fixtures::verb_component(
            r#"(import "rest-act:plugin/host@0.1.0" (instance
                 (type $l (enum "trace" "debug" "info" "warn" "error"))
                 (export "log-level" (type $ll (eq $l)))
                 (export "log" (func (param "level" $ll) (param "message" string)))))"#,
        ),
    );
}

/// The inner WASI shim is typed in the runtime and compiler builds only once the WASI work lands, so
/// this case stays red until then.
#[test]
fn a_nonexistent_wasi_member_is_refused_naming_the_instance() {
    let wasm = fixtures::verb_component(r#"(import "wasi:cli/nonexistent@0.2.6" (instance (export "f" (func))))"#);
    let msg = both_refuse("wasi member the host lacks", &wasm, "disallowed-import");
    assert!(msg.contains("wasi:cli/nonexistent@0.2.6"), "{msg}");
}

#[test]
fn a_trap_message_is_short_and_carries_no_function_name() {
    let name_len = 50_000;
    let wasm = fixtures::long_named_trap(name_len);
    let env = fixtures::compiled(&wasm);
    let paired = Pair::get().run_envelope(&env, fixtures::FUEL, fixtures::MEMORY, b"", Doubles::default());
    let direct = Direct::get().run(&wasm, b"", fixtures::FUEL, fixtures::MEMORY, Doubles::default());
    let (p, d) = (paired.err(), direct.err());
    assert_eq!(d.code, "trap", "the oracle must trap: {d:?}");
    assert_eq!(p.code, "trap", "{}", p.message.chars().take(200).collect::<String>());
    assert!(p.message.len() <= 1024, "the trap message is {} bytes", p.message.len());
    assert!(!p.message.contains("NNNN"), "the message carries the verb's function names");
    assert_eq!(p.message, d.message, "the text restactd gives the same trap");
}

/// Known gap: the runner sizes runtime data without copy-on-write images, one entry per active data
/// segment where restactd has one per memory, so it refuses what restactd accepts. The runner is
/// the stricter side, and this keeps it that way.
#[test]
fn many_active_data_segments_instantiated_often_are_refused_by_the_runner_only() {
    let mut s = String::from("(component (core module $d (memory 1) ");
    for _ in 0..30_000 {
        s.push_str(r#"(data (i32.const 0) "x")"#);
    }
    s.push(')');
    for _ in 0..8 {
        s.push_str("(core instance (instantiate $d))");
    }
    s.push_str(INVOKE_FIELDS);
    s.push(')');
    let wasm = fixtures::wat(&s);
    assert_eq!(restactd(&wasm), None, "restactd accepts it, so the case still shows the gap");
    let r = runner(&wasm).expect("the runner refuses a component whose instance state is over 1 MiB");
    assert_eq!(r.0, "invalid-component", "{}: {}", r.0, r.1);
    assert!(r.1.len() <= 1024);
}
