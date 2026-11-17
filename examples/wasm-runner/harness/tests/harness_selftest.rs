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
        compiles_as_a_component(&p);
    }
}

/// A padded component still compiles: the custom section is well formed.
fn compiles_as_a_component(bytes: &[u8]) {
    let e = wasmtime::Engine::default();
    wasmtime::component::Component::new(&e, bytes).expect("padded component compiles");
}

fn envelope_bytes(version: u8, imports: &[&str], functions: Option<&[&str]>) -> Vec<u8> {
    let mut b = vec![version];
    b.extend_from_slice(&[7u8; 32]);
    for list in std::iter::once(imports).chain(functions) {
        b.extend_from_slice(&(list.len() as u32).to_le_bytes());
        for n in list {
            b.extend_from_slice(&(n.len() as u16).to_le_bytes());
            b.extend_from_slice(n.as_bytes());
        }
    }
    b.extend_from_slice(b"ARTIFACT");
    b
}

#[test]
fn envelope_round_trips_and_the_run_header_has_its_documented_size() {
    let b = envelope_bytes(2, &["a:b/c@1.0.0", "wasi:cli/exit"], Some(&["a:b/c@1.0.0#f", "wasi:cli/exit#exit"]));
    let e = Envelope::parse(&b).unwrap();
    assert_eq!(e.imports, ["a:b/c@1.0.0", "wasi:cli/exit"]);
    assert_eq!(e.functions, ["a:b/c@1.0.0#f", "wasi:cli/exit#exit"]);
    assert_eq!(e.artifact, b"ARTIFACT");
    assert_eq!(RunHeader::new(b"x", 1, 65536).encode().len(), frame::HEADER_LEN);
}

#[test]
fn the_envelope_version_is_two() {
    assert_eq!(ENVELOPE_VERSION, 2);
}

#[test]
fn a_version_one_envelope_is_refused_with_the_version_message() {
    let v1 = envelope_bytes(1, &["a:b/c@1.0.0"], None);
    assert_eq!(Envelope::parse(&v1).unwrap_err(), "envelope version 1, expected 2");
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
    let e = r.err();
    assert_eq!((e.code.as_str(), e.message.as_str()), ("internal", "boom"));
}

#[test]
fn direct_mode_policy_gives_the_vector_verdict_for_every_entry() {
    let path = fixtures::repo_root().join("examples/wasm-runner/tests/import-policy.json");
    let doc: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(doc["refusal_text"], frame::DISALLOWED_IMPORT_TEMPLATE, "the harness's refusal text drifted from the vector");
    let d = Direct::get();
    for e in doc["entries"].as_array().unwrap() {
        let name = e["import"].as_str().unwrap();
        let ours = d.run(&fixtures::importing(name), b"", FUEL, MEM, Doubles::default());
        if e.get("restactd").and_then(|v| v.as_str()) == Some("invalid-component") {
            assert_eq!(ours.err().code, "invalid-component", "{name}: not a valid extern name, so compile refuses it");
            continue;
        }
        let accepted = ours.result.is_ok();
        let gap = e.get("known_gap").is_some();
        // A known gap is a name restactd accepts and the runner refuses.
        // A name restactd's deploy refuses despite its static allowlist is refused here too.
        let deploy_refused = e.get("restactd_deploy").and_then(|v| v.as_str()) == Some("disallowed-import");
        let want = e["runner"] == "accept" || (gap && !deploy_refused);
        assert_eq!(accepted, want, "{name}: direct mode answered {:?}", ours.result.as_ref().err());
        if !accepted {
            assert_eq!(ours.err().message, frame::disallowed_import_message(name), "{name}");
        }
    }
}

#[test]
fn the_probe_answers_each_interface_function_with_the_doubles_values() {
    let d = Direct::get();
    let p = fixtures::probe();
    let run = |i: &str| d.run(&p, i.as_bytes(), FUEL, MEM, Doubles::default());
    assert_eq!(run("invoker").ok(), b"invoker-sub");
    assert_eq!(run("actor").ok(), b"actor-sub");
    assert_eq!(run("claim tier").ok(), b"gold");
    assert_eq!(run("obj-get-bytes").ok(), b"application/x-probe:000102feff");
    assert_eq!(run("obj-shape-at /x").ok(), br#"["p1", "p2"]|["c1"]|["v1", "v2"]"#);
    assert_eq!(run("obj-query /q 10").ok(), b"/q/a[kind=text:doc]@json:3;/q/b[kind=text:doc]@json:2|json:2:/q/b");
    assert_eq!(run("llm c1 hello").ok(), b"double completion:hello|end|double|1/2/0/Some(7)/2");
    assert_eq!(run("random 40").ok().len(), 80);
    let set = run("obj-set-bytes text/plain some data");
    assert_eq!(set.ok(), b"ok");
    assert_eq!(set.trace.of("object.set-bytes"), vec![r#"object.set-bytes("text/plain", [115, 111, 109, 101, 32, 100, 97, 116, 97])"#]);
    let cas = run("obj-set-at-if /p n - v");
    assert_eq!(cas.ok(), b"ok");
    assert!(cas.trace.of("object.set-at-if")[0].contains("None"));
}

#[test]
fn direct_ranks_a_denied_growth_before_fuel_and_maps_stack_overflow_to_memory_limit() {
    let d = Direct::get();
    let small = wasm_runner_harness::frame::MIN_INNER_MEMORY;
    assert_eq!(d.run(&fixtures::grow_then_loop(), b"", 1_000_000, small, Doubles::default()).err().code, "memory-limit");
    assert_eq!(d.run(&fixtures::recurse(), b"", FUEL, MEM, Doubles::default()).err().code, "memory-limit");
}

#[test]
fn direct_mode_gives_the_order_controls_their_answers() {
    let d = Direct::get();
    let small = wasm_runner_harness::frame::MIN_INNER_MEMORY;
    assert_eq!(d.run(&fixtures::loop_only(), b"", 1_000_000, MEM, Doubles::default()).err().code, "cpu-budget");
    assert_eq!(d.run(&fixtures::grow_then_loop(), b"", 1_000_000, 256 * 1024 * 1024, Doubles::default()).err().code, "cpu-budget");
    assert_eq!(d.run(&fixtures::grow_then_return(), b"", 1_000_000, small, Doubles::default()).ok(), b"");
}

#[test]
fn pulley_variants_compile_and_differ_from_the_baseline() {
    use wasm_runner_harness::pulley::{artifact, Variant};
    let demo = fixtures::demo();
    let base = artifact(&demo, Variant::Baseline);
    assert!(!base.is_empty());
    for v in [Variant::Gc, Variant::GuardSize] {
        assert!(artifact(&demo, v) != base, "{v:?} produced the baseline's bytes");
    }
}

#[test]
fn direct_mode_reports_the_probes_top_level_imports() {
    let imports = Direct::get().imports(&fixtures::probe());
    assert!(imports.iter().any(|n| n.starts_with("rest-act:plugin/host@")), "{imports:?}");
}

#[test]
fn direct_mode_fuel_needed_for_the_trivial_verb_is_the_same_with_a_large_artifact() {
    let d = Direct::get();
    let need = |wasm: &[u8]| (1..2000u64).find(|f| d.run(wasm, b"", *f, MEM, Doubles::default()).result.is_ok());
    let small = need(&fixtures::verb_component("")).expect("small verb finishes");
    let large = need(&fixtures::padded_by_data(4 * 1024 * 1024)).expect("large verb finishes");
    eprintln!("direct mode: smallest fuel small={small} large={large}");
    assert_eq!(small, large);
    assert_eq!(small, 4, "tests/integrity.rs holds the pair to this number");
}

#[test]
fn only_an_address_map_artifact_carries_the_addrmap_section_name() {
    use wasm_runner_harness::pulley::{artifact, Variant};
    let has = |b: &[u8]| b.windows(ADDRMAP.len()).any(|w| w == ADDRMAP);
    let demo = fixtures::demo();
    assert!(!has(&artifact(&demo, Variant::Baseline)));
    assert!(has(&artifact(&demo, Variant::AddressMap)), "the marker no longer shows an address map");
}

const ADDRMAP: &[u8] = b".wasmtime.addrmap";

// The WASI cells and the probe's WASI commands, run natively: the fixtures are sound, and the
// interception the wait test relies on fires.

fn served_directly(wasm: &[u8]) -> u32 {
    let r = Direct::get().run(wasm, b"", FUEL, MEM, Doubles::default());
    u32::from_le_bytes(r.ok().try_into().expect("a four byte answer"))
}

#[test]
fn direct_serves_every_wasi_fixture_at_a_count_under_its_cap() {
    use wasm_runner_harness::wasi_fixtures as wf;
    assert_eq!(served_directly(&wf::random(65_536, false)), 65_536);
    assert_eq!(served_directly(&wf::random(65_536, true)), 65_536);
    assert_eq!(served_directly(&wf::write(65_536)), 0);
    assert_eq!(served_directly(&wf::write_method("blocking-write-and-flush", 4096)), 0);
    assert_eq!(served_directly(&wf::write_zeroes("write-zeroes", 65_536)), 0);
    assert_eq!(served_directly(&wf::write_zeroes("blocking-write-zeroes-and-flush", 4096)), 0);
    assert_eq!(served_directly(&wf::check_write()), 65_536);
    assert_eq!(served_directly(&wf::nested_poll(10_000)), 10_000);
    assert_eq!(served_directly(&wf::poll_list(9_000)), 9_000);
    let _ = served_directly(&wf::own_resources(9_999));
    let _ = served_directly(&wf::handles(9_999));
}

#[test]
fn direct_runs_the_probes_wasi_commands() {
    let run = |input: &str| Direct::get().run(&fixtures::probe(), input.as_bytes(), FUEL, MEM, Doubles::default());
    assert_eq!(run("env").ok(), b"0|0");
    assert_eq!(run("stdin").ok(), b"0");
    assert_eq!(run("stdout 100000").ok(), b"true");
    assert_eq!(run("stderr 100000").ok(), b"true");
    assert_eq!(run("preopens").ok(), b"0");
    assert_eq!(run("open /etc/passwd").ok(), b"false");
    assert_eq!(run("random 16").ok().len(), 32);
    assert_eq!(run("exit 3").err().code, "trap");
    assert!(!run("random-u64").ok().is_empty());
    assert_eq!(run("insecure-random-u64 2").ok().iter().filter(|b| **b == b',').count(), 1);
    assert_eq!(run("insecure-seed").ok().iter().filter(|b| **b == b':').count(), 1);
    // The clock double's subscription is traced, so a wait that reaches it can be asserted.
    let r = run("poll 20");
    assert_eq!(r.ok(), b"ok");
    assert_eq!(r.trace.of("clock."), vec!["clock.subscribe-duration(20000000)"]);
}

#[test]
fn a_denying_double_answers_every_fallible_call_with_its_error() {
    let calls = [
        ("compose other:verb x", "compose.invoke("),
        ("publish t n d", "event.publish("),
        ("obj-set k v", "object.set("),
        ("obj-set-at /p k v", "object.set-at("),
        ("obj-set-at-if /p k - v", "object.set-at-if("),
        ("obj-remove k", "object.remove("),
        ("obj-remove-at /p k", "object.remove-at("),
        ("obj-set-bytes text/plain b", "object.set-bytes("),
        ("obj-set-bytes-at /p text/plain b", "object.set-bytes-at("),
        ("llm conn prompt", "llm.complete("),
    ];
    for (input, call) in calls {
        let d = Doubles::default().denying("forbidden", "no");
        let r = Direct::get().run(&fixtures::probe(), input.as_bytes(), FUEL, MEM, d);
        let e = r.err();
        assert_eq!((e.code.as_str(), e.message.as_str()), ("forbidden", "no"), "{input}");
        assert_eq!(r.trace.of(call).len(), 1, "{input}");
    }
}

#[test]
fn a_wait_clamp_cuts_the_outer_subscription_and_the_trace_keeps_the_request() {
    let env = wasm_runner_harness::Env { wait_clamp_ns: Some(100_000_000), ..Default::default() };
    let started = std::time::Instant::now();
    let r = Direct::get().run_in(&fixtures::probe(), b"poll 5000", FUEL, MEM, &env, Doubles::default());
    assert_eq!(r.ok(), b"ok");
    assert_eq!(r.trace.of("clock."), vec!["clock.subscribe-duration(5000000000)"]);
    assert!(started.elapsed() < std::time::Duration::from_secs(3));
}

#[test]
fn direct_runs_an_instant_wait_through_one_traced_subscription() {
    let env = wasm_runner_harness::Env { wait_clamp_ns: Some(100_000_000), ..Default::default() };
    let started = std::time::Instant::now();
    let r = Direct::get().run_in(&fixtures::probe(), b"poll-until 5000", FUEL, MEM, &env, Doubles::default());
    assert_eq!(r.ok(), b"ok");
    assert_eq!(r.trace.of("clock.subscribe-").len(), 1);
    assert!(started.elapsed() < std::time::Duration::from_secs(3));
    // The unclamped cell's shape, on a 10 s base: about the asked 300 ms, not the base.
    let env = wasm_runner_harness::Env { mono_ns: 10_000_000_000, ..Default::default() };
    let started = std::time::Instant::now();
    let r = Direct::get().run_in(&fixtures::probe(), b"poll-until 300", FUEL, MEM, &env, Doubles::default());
    let took = started.elapsed();
    assert_eq!(r.ok(), b"ok");
    assert!(took >= std::time::Duration::from_millis(250) && took < std::time::Duration::from_secs(3), "{took:?}");
    let r = Direct::get().run(&fixtures::probe(), b"llm-bare c hello", FUEL, MEM, Doubles::default());
    assert!(String::from_utf8_lossy(r.ok()).contains("hello"));
}
