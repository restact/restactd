//! The same verb gives the same answer and makes the same host and compose calls whether restactd's
//! engine runs it directly or the compiler and runner pair runs it from an artifact.
use wasm_runner_harness::direct::Direct;
use wasm_runner_harness::fixtures::{self, FUEL, MEMORY};
use wasm_runner_harness::{Doubles, Pair, Reply};

fn direct(wasm: &[u8], input: &str, d: Doubles) -> Reply {
    Direct::get().run(wasm, input.as_bytes(), FUEL, MEMORY, d)
}

fn paired(wasm: &[u8], input: &str, d: Doubles) -> Reply {
    let env = fixtures::compiled(wasm);
    Pair::get().run_envelope(&env, FUEL, MEMORY, input.as_bytes(), d)
}

/// A compose double that answers by verb, so a mismatch in what was asked shows in the output.
fn doubles() -> Doubles {
    Doubles::default().with_compose(|verb, input| match verb {
        "other:missing" => Err(("not-found".into(), "no such verb".into())),
        v => Ok(format!("<{v}|{}>", String::from_utf8_lossy(input)).into_bytes()),
    })
}

fn same(wasm: &[u8], input: &str) {
    let (d, p) = (direct(wasm, input, doubles()), paired(wasm, input, doubles()));
    assert_eq!(p.result, d.result, "answer for {input:?}");
    assert_eq!(p.trace, d.trace, "trace for {input:?}");
}

#[test]
fn demo_gives_the_same_output_and_trace_directly_and_through_the_pair() {
    let demo = fixtures::demo();
    for input in ["count one two three", "echo hello", "log written", "burn 1000", "call other:verb payload", "call other:missing x"] {
        same(&demo, input);
    }
    // The traces are not empty, so equality is not two blank lists agreeing.
    assert!(!direct(&demo, "log written", doubles()).trace.lines().is_empty());
    assert_eq!(direct(&demo, "call other:verb p", doubles()).trace.of("compose.").len(), 1);
}

#[test]
fn word_count_gives_the_same_output_and_trace_directly_and_through_the_pair() {
    let wc = fixtures::word_count();
    for input in ["one two three four", "", "   spaced   out  "] {
        same(&wc, input);
    }
    assert_eq!(paired(&fixtures::word_count(), "a b c", doubles()).ok(), b"3");
}

#[test]
fn the_probe_gives_the_same_output_and_trace_directly_and_through_the_pair() {
    let probe = fixtures::probe();
    for input in ["echo a b", "log warn careful now", "compose other:verb x y", "forge not-found nope", "forge cpu-budget m"] {
        let (d, p) = (direct(&probe, input, doubles()), paired(&probe, input, doubles()));
        // A forged runner code is the one place the two sides differ on purpose: restactd's own
        // gate words it, the runner mints the sentence.
        if input.starts_with("forge cpu-budget") {
            assert_eq!(p.err().code, "invalid-input");
            continue;
        }
        assert_eq!(p.result, d.result, "answer for {input:?}");
        assert_eq!(p.trace, d.trace, "trace for {input:?}");
    }
}

#[test]
fn netizen_is_refused_the_same_way_directly_and_through_the_pair() {
    let netizen = fixtures::netizen();
    let d = direct(&netizen, "", doubles());
    let p = Pair::get().validate(&netizen).expect_err("the pair accepted a component that imports sockets");
    assert_eq!(d.err().code, "disallowed-import");
    assert_eq!((p.code.as_str(), p.message.as_str()), (d.err().code.as_str(), d.err().message.as_str()));
}

#[test]
fn unbounded_recursion_answers_the_same_code_in_both_modes() {
    let wasm = fixtures::recurse();
    let (d, p) = (direct(&wasm, "", doubles()), paired(&wasm, "", doubles()));
    assert_eq!(d.err().code, "memory-limit");
    assert_eq!(p.result, d.result);
}
