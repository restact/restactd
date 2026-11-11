//! The harness's own plumbing, exercised without the runner components: these pass today, so a
//! red result in the other suites means the runner, not the harness.
use wasm_runner_harness::direct::Direct;
use wasm_runner_harness::fixtures::{self, oob};
use wasm_runner_harness::frame::{self, Envelope, RunHeader, ENVELOPE_VERSION};
use wasm_runner_harness::Doubles;

const FUEL: u64 = 1_000_000_000;
const MEM: u64 = 64 * 1024 * 1024;

#[test]
fn direct_runs_the_probe_and_records_the_calls_it_made() {
    let r = Direct::get().run(&fixtures::probe(), b"compose other:verb hello", FUEL, MEM, Doubles::default());
    assert_eq!(r.ok(), b"composed:other:verb:hello");
    assert_eq!(r.trace.of("compose."), vec![r#"compose.invoke("other:verb", "hello")"#]);
}

#[test]
fn direct_hands_an_inner_error_back_with_its_code_and_message() {
    let r = Direct::get().run(&fixtures::probe(), b"forge not-found gone away", FUEL, MEM, Doubles::default());
    let e = r.err();
    assert_eq!((e.code.as_str(), e.message.as_str()), ("not-found", "gone away"));
}

#[test]
fn direct_classifies_fuel_memory_and_other_traps() {
    let d = Direct::get();
    let demo = fixtures::demo();
    assert_eq!(d.run(&demo, b"loop", 100_000, MEM, Doubles::default()).err().code, "cpu-budget");
    assert_eq!(d.run(&demo, b"grow 8", FUEL, 4 * 1024 * 1024, Doubles::default()).err().code, "memory-limit");
    assert_eq!(d.run(&demo, b"grow 8", FUEL, MEM, Doubles::default()).ok(), b"8388608");
}

#[test]
fn the_out_of_bounds_component_traps_natively_and_its_controls_answer() {
    let d = Direct::get();
    let c = fixtures::oob_component();
    for ok in [oob::CONTROL, oob::GROW_CONTROL] {
        assert_eq!(d.run(&c, &[ok], FUEL, MEM, Doubles::default()).result.map(|b| b.len()), Ok(4), "selector {ok}");
    }
    for bad in [oob::STRADDLE, oob::GROW_STRADDLE, oob::LARGE_OFFSET, oob::ONE_BYTE_OVER] {
        assert_eq!(d.run(&c, &[bad], FUEL, MEM, Doubles::default()).err().code, "trap", "selector {bad}");
    }
}

#[test]
fn direct_applies_restactds_import_policy_in_its_order() {
    let d = Direct::get();
    let r = d.run(&fixtures::importing("wasi:sockets/tcp@0.2.0"), b"", FUEL, MEM, Doubles::default());
    assert_eq!(r.err().code, "disallowed-import");
    assert_eq!(d.run(&fixtures::importing("rest-act:plugin/host@0.1.0"), b"", FUEL, MEM, Doubles::default()).ok(), b"");
}

#[test]
fn pad_to_reaches_exact_sizes_across_leb_boundaries() {
    let base = fixtures::verb_component("");
    for total in [base.len() + 20, 300, 20_000, 3_000_000, frame::MAX_COMPONENT_BYTES, frame::MAX_COMPONENT_BYTES + 1] {
        let p = fixtures::pad_to(&base, total);
        assert_eq!(p.len(), total);
        wasmparser_free_check(&p);
    }
}

/// A padded component still compiles: the custom section is well formed.
fn wasmparser_free_check(bytes: &[u8]) {
    let e = wasmtime::Engine::default();
    wasmtime::component::Component::new(&e, bytes).expect("padded component compiles");
}

#[test]
fn envelope_round_trips_and_the_run_header_has_its_documented_size() {
    let mut b = vec![ENVELOPE_VERSION];
    b.extend_from_slice(&[7u8; 32]);
    b.extend_from_slice(&2u32.to_le_bytes());
    for n in ["a:b/c@1.0.0", "wasi:cli/exit"] {
        b.extend_from_slice(&(n.len() as u16).to_le_bytes());
        b.extend_from_slice(n.as_bytes());
    }
    b.extend_from_slice(b"ARTIFACT");
    let e = Envelope::parse(&b).unwrap();
    assert_eq!(e.imports, ["a:b/c@1.0.0", "wasi:cli/exit"]);
    assert_eq!(e.artifact, b"ARTIFACT");
    assert_eq!(RunHeader::new(b"x", 1, 65536).encode().len(), frame::HEADER_LEN);
}

#[test]
fn direct_answers_every_input_the_parity_suite_sends() {
    let d = Direct::get();
    let demo = fixtures::demo();
    let missing = Doubles::default().with_compose(|_, _| Err(("not-found".into(), "no such verb".into())));
    assert_eq!(d.run(&demo, b"call other:missing x", FUEL, MEM, missing).err().code, "not-found");
    for input in ["count one two", "echo hello", "log written", "burn 1000", "call other:verb payload"] {
        let r = d.run(&demo, input.as_bytes(), FUEL, MEM, Doubles::default());
        assert!(r.result.is_ok(), "{input}: {:?}", r.result);
    }
    let wc = fixtures::word_count();
    for input in ["one two three four", "", "   spaced   out  "] {
        assert!(d.run(&wc, input.as_bytes(), FUEL, MEM, Doubles::default()).result.is_ok(), "{input:?}");
    }
    let r = d.run(&fixtures::probe(), b"compose-forge other:verb internal boom", FUEL, MEM, Doubles::default());
    assert_eq!(r.err().code, "internal");
}
