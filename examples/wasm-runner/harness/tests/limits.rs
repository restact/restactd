//! The header's fuel and memory are honoured, not a constant: the same verb fails under a small
//! value and succeeds under a larger one, each with the code restactd answers.
use wasm_runner_harness::fixtures::{self, MEMORY};
use wasm_runner_harness::frame::RunHeader;
use wasm_runner_harness::{Doubles, Pair};

fn run(wasm: &[u8], input: &str, fuel: u64, memory: u64) -> wasm_runner_harness::Reply {
    let env = fixtures::compiled(wasm);
    Pair::get().run_envelope(&env, fuel, memory, input.as_bytes(), Doubles::default())
}

#[test]
fn an_endless_loop_answers_cpu_budget_under_the_header_fuel() {
    let demo = fixtures::demo();
    for fuel in [10_000u64, 1_000_000, 50_000_000] {
        let e = run(&demo, "loop", fuel, MEMORY);
        assert_eq!(e.err().code, "cpu-budget", "fuel {fuel}: {:?}", e.err());
    }
}

#[test]
fn a_bounded_burn_fails_under_small_fuel_and_succeeds_under_larger() {
    let demo = fixtures::demo();
    let small = run(&demo, "burn 200000", 10_000, MEMORY);
    assert_eq!(small.err().code, "cpu-budget", "{:?}", small.err());
    let large = run(&demo, "burn 200000", 1_000_000_000, MEMORY);
    assert_eq!(large.ok(), b"burned 200000");
}

#[test]
fn fuel_is_per_frame_so_a_spent_frame_does_not_starve_the_next() {
    let demo = fixtures::demo();
    assert_eq!(run(&demo, "loop", 1_000_000, MEMORY).err().code, "cpu-budget");
    assert_eq!(run(&demo, "burn 1000", 1_000_000_000, MEMORY).ok(), b"burned 1000");
}

#[test]
fn growing_past_the_header_memory_answers_memory_limit() {
    let demo = fixtures::demo();
    let r = run(&demo, "grow 8", 10_000_000_000, 4 * 1024 * 1024);
    assert_eq!(r.err().code, "memory-limit", "{:?}", r.err());
}

#[test]
fn the_same_growth_succeeds_under_a_larger_memory_cap() {
    let demo = fixtures::demo();
    assert_eq!(run(&demo, "grow 8", 10_000_000_000, MEMORY).ok(), b"8388608");
}

#[test]
fn the_cap_follows_the_header_not_a_constant() {
    let demo = fixtures::demo();
    // 24 MiB fits under 64 MiB and not under 16 MiB: a fixed ceiling cannot give both answers.
    assert_eq!(run(&demo, "grow 24", 10_000_000_000, 16 * 1024 * 1024).err().code, "memory-limit");
    assert_eq!(run(&demo, "grow 24", 10_000_000_000, 64 * 1024 * 1024).ok(), b"25165824");
}

#[test]
fn a_header_for_another_artifact_size_does_not_change_the_limit_semantics() {
    // The limit applies to the verb, not to the artifact copy: a large artifact under a cap smaller
    // than itself still runs when the verb needs little.
    let demo = fixtures::demo();
    let env = fixtures::compiled(&demo);
    let h = RunHeader { expected_sha256: env.sha256, ..RunHeader::new(&env.artifact, 1_000_000_000, 16 * 1024 * 1024) };
    let r = Pair::get().run(&h, &env.artifact, b"echo hi", Doubles::default());
    assert_eq!(r.ok(), b"hi");
}
