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
fn fuel_limits_and_per_frame_isolation() {
    let demo = fixtures::demo();
    for fuel in [10_000u64, 1_000_000, 50_000_000] {
        let e = run(&demo, "loop", fuel, MEMORY);
        assert_eq!(e.err().code, "cpu-budget", "fuel {fuel}: {:?}", e.err());
    }
    assert_eq!(run(&demo, "burn 200000", 10_000, MEMORY).err().code, "cpu-budget");
    assert_eq!(run(&demo, "burn 200000", 1_000_000_000, MEMORY).ok(), b"burned 200000");

    // Per-frame isolation: spent frame does not starve the next.
    assert_eq!(run(&demo, "loop", 1_000_000, MEMORY).err().code, "cpu-budget");
    assert_eq!(run(&demo, "burn 1000", 1_000_000_000, MEMORY).ok(), b"burned 1000");
}

#[test]
fn memory_limits_follow_header_and_exempt_artifact_copy() {
    let demo = fixtures::demo();
    assert_eq!(run(&demo, "grow 8", 10_000_000_000, 4 * 1024 * 1024).err().code, "memory-limit");
    assert_eq!(run(&demo, "grow 8", 10_000_000_000, MEMORY).ok(), b"8388608");
    // 24 MiB fits under 64 MiB and not under 16 MiB: a fixed ceiling cannot give both answers.
    assert_eq!(run(&demo, "grow 24", 10_000_000_000, 16 * 1024 * 1024).err().code, "memory-limit");
    assert_eq!(run(&demo, "grow 24", 10_000_000_000, 64 * 1024 * 1024).ok(), b"25165824");

    // The artifact is larger than the smallest cap the header allows; a verb that needs one page
    // still runs under it.
    let big = fixtures::wat(&format!(
        r#"(component
          (core module $pad (data "{}"))
          {})"#,
        "a".repeat(200_000),
        fixtures::INVOKE_FIELDS
    ));
    let env = fixtures::compiled(&big);
    assert!(env.artifact.len() as u64 > wasm_runner_harness::frame::MIN_INNER_MEMORY);
    let h = RunHeader { expected_sha256: env.sha256, ..RunHeader::new(&env.artifact, 1_000_000_000, wasm_runner_harness::frame::MIN_INNER_MEMORY) };
    assert_eq!(Pair::get().run(&h, &env.artifact, b"", Doubles::default()).ok(), b"");
}

#[test]
fn denied_growth_outranks_fuel_and_recursion_maps_to_memory_limit() {
    assert_eq!(run(&fixtures::grow_then_loop(), "", 1_000_000, wasm_runner_harness::frame::MIN_INNER_MEMORY).err().code, "memory-limit");
    assert_eq!(run(&fixtures::recurse(), "", 1_000_000_000, MEMORY).err().code, "memory-limit");
    assert_eq!(run(&fixtures::loop_only(), "", 1_000_000, MEMORY).err().code, "cpu-budget");
    assert_eq!(run(&fixtures::grow_then_loop(), "", 1_000_000, 256 * 1024 * 1024).err().code, "cpu-budget");
}

// The cap allows the 64 MiB growth here, so only fuel can end the loop.
#[test]
fn a_denied_growth_is_not_itself_a_trap() {
    let r = run(&fixtures::grow_then_return(), "", 1_000_000, wasm_runner_harness::frame::MIN_INNER_MEMORY);
    assert_eq!(r.ok(), b"");
}
