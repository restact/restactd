//! The ADR-0024 outer frame is unchanged; the wasm-runner's script segments are not. Every
//! malformed frame answers `internal`, and each case mutates one field of a frame that otherwise
//! runs, so the refusal can only be that field.
use wasm_runner_harness::fixtures::{self, FUEL, MEMORY};
use wasm_runner_harness::frame::{self, Envelope, RunHeader, MODE_RUN, MODE_VALIDATE};
use wasm_runner_harness::{Doubles, Env, Pair, Reply};

fn probe() -> Envelope {
    fixtures::compiled(&fixtures::probe())
}

fn send_run(frame: &[u8]) -> Reply {
    Pair::get().runner_call(frame, &Env::default(), Doubles::default())
}

fn assert_internal(r: &Reply, what: &str) {
    let e = r.err();
    assert_eq!(e.code, "internal", "{what}: answered {} ({})", e.code, e.message);
    assert!(!e.message.is_empty(), "{what}: the refusal carries no text");
}

fn header(env: &Envelope) -> RunHeader {
    RunHeader { expected_sha256: env.sha256, ..RunHeader::new(&env.artifact, FUEL, MEMORY) }
}

fn run_with(h: &RunHeader, env: &Envelope) -> Reply {
    send_run(&frame::run_frame(h, &env.artifact, b"echo hi"))
}

/// The unmutated frame runs. Every refusal below first proves this, so a runner that refuses every
/// RUN frame cannot pass for refusing the one field a test breaks.
fn control(env: &Envelope) {
    let r = run_with(&header(env), env);
    assert_eq!(r.ok(), b"hi", "the unmutated frame must run before a mutation can be blamed");
}

#[test]
fn a_valid_run_frame_answers_the_verbs_output() {
    let env = probe();
    assert_eq!(run_with(&header(&env), &env).ok(), b"hi");
}

#[test]
fn a_wrong_magic_is_internal_on_both_builds() {
    let env = probe();
    control(&env);
    let component = fixtures::verb_component("");
    assert!(Pair::get().validate(&component).is_ok(), "the unmutated VALIDATE frame must run first");
    for magic in [[0x00, 0x41], [0x52, 0x00], [0x41, 0x52]] {
        let mut run = frame::run_frame(&header(&env), &env.artifact, b"echo hi");
        run[..2].copy_from_slice(&magic);
        assert_internal(&send_run(&run), &format!("magic {magic:02x?} to the runner"));
        let mut validate = frame::validate_frame(&component);
        validate[..2].copy_from_slice(&magic);
        let r = Pair::get().compiler_call(&validate, &Env::default(), Doubles::default());
        assert_internal(&r, &format!("magic {magic:02x?} to the compiler"));
    }
}

#[test]
fn a_frame_shorter_than_its_own_prefix_or_declared_length_is_internal() {
    let env = probe();
    control(&env);
    let full = frame::run_frame(&header(&env), &env.artifact, b"echo hi");
    for cut in [0usize, 1, 2, 3, 6] {
        assert_internal(&send_run(&full[..cut]), &format!("a frame cut to {cut} bytes"));
    }
    // The declared script length reaches past the end of the frame.
    let mut f = full.clone();
    f[3..7].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_internal(&send_run(&f), "a script length past the end of the frame");
}

#[test]
fn a_run_header_shorter_than_its_fixed_size_is_internal() {
    control(&probe());
    for len in [0usize, 1, 4, 20, frame::HEADER_LEN - 1] {
        let mut script = vec![0u8; len];
        if let Some(v) = script.first_mut() {
            *v = frame::HEADER_VERSION;
        }
        assert_internal(&send_run(&frame::outer(MODE_RUN, &script, b"echo hi")), &format!("a {len}-byte header"));
    }
}

#[test]
fn a_header_version_other_than_one_is_internal() {
    let env = probe();
    control(&env);
    for v in [0u8, 2, 0x7f, 0xff] {
        let h = RunHeader { version: v, ..header(&env) };
        assert_internal(&run_with(&h, &env), &format!("header version {v}"));
    }
}

#[test]
fn a_non_zero_reserved_byte_is_internal_at_each_position() {
    let env = probe();
    control(&env);
    for at in 0..3 {
        let mut reserved = [0u8; 3];
        reserved[at] = 1;
        let h = RunHeader { reserved, ..header(&env) };
        assert_internal(&run_with(&h, &env), &format!("reserved byte {at} set"));
    }
}

#[test]
fn fuel_of_zero_or_above_the_maximum_is_internal() {
    let env = probe();
    control(&env);
    for fuel in [0, frame::MAX_INNER_FUEL + 1, u64::MAX] {
        let h = RunHeader { fuel, ..header(&env) };
        assert_internal(&run_with(&h, &env), &format!("fuel {fuel}"));
    }
}

#[test]
fn memory_below_the_minimum_or_above_the_maximum_is_internal() {
    let env = probe();
    control(&env);
    for memory in [0, 1, frame::MIN_INNER_MEMORY - 1, frame::MAX_INNER_MEMORY + 1, u64::MAX] {
        let h = RunHeader { memory, ..header(&env) };
        assert_internal(&run_with(&h, &env), &format!("memory {memory}"));
    }
}

#[test]
fn the_ceilings_themselves_are_accepted() {
    let env = probe();
    let h = RunHeader { fuel: frame::MAX_INNER_FUEL, memory: frame::MAX_INNER_MEMORY, ..header(&env) };
    assert_eq!(run_with(&h, &env).ok(), b"hi", "fuel and memory at their maxima");
    // A component that needs exactly one page runs under the minimum memory.
    let tiny = fixtures::compiled(&fixtures::verb_component(""));
    let h = RunHeader { memory: frame::MIN_INNER_MEMORY, ..RunHeader::new(&tiny.artifact, FUEL, 0) };
    let h = RunHeader { expected_sha256: tiny.sha256, ..h };
    let r = send_run(&frame::run_frame(&h, &tiny.artifact, b""));
    assert_eq!(r.ok(), b"", "memory at the 64 KiB minimum");
}

#[test]
fn an_unknown_mode_is_unsupported_on_both_builds() {
    let env = probe();
    control(&env);
    // 0x03 is the runtime build's HTTP RUN, so only the compiler build does not know it; the option bit of the
    // script runners' frames (0x80) is nobody's here.
    for (build, modes) in [("compiler", &[0x00u8, 0x03, 0x04, 0x81, 0x83, 0xff][..]), ("runner", &[0x00u8, 0x04, 0x81, 0x83, 0xff][..])] {
        for &mode in modes {
            let f = frame::outer(mode, &env.artifact, b"");
            let r = match build {
                "compiler" => Pair::get().compiler_call(&f, &Env::default(), Doubles::default()),
                _ => send_run(&f),
            };
            let e = r.err();
            assert_eq!(e.code, "internal", "mode {mode:#04x} to the {build}");
            assert!(e.message.contains("unsupported frame mode"), "mode {mode:#04x} to the {build}: {}", e.message);
        }
    }
}

#[test]
fn the_http_mode_is_known_to_the_runtime_build_and_reads_the_run_header() {
    let env = probe();
    control(&env);
    // A script that is no run header is refused as one, so the runner parsed it as a RUN frame rather than refusing the mode.
    let r = send_run(&frame::outer(frame::MODE_HTTP, b"", b""));
    let e = r.err();
    assert_eq!(e.code, "internal");
    assert!(!e.message.contains("unsupported frame mode"), "0x03 is a mode of the runtime build: {}", e.message);
    assert!(e.message.contains("invalid run header"), "{}", e.message);
}

#[test]
fn run_sent_to_the_compiler_and_validate_sent_to_the_runner_are_unsupported() {
    let env = probe();
    control(&env);
    let run = frame::run_frame(&header(&env), &env.artifact, b"echo hi");
    let r = Pair::get().compiler_call(&run, &Env::default(), Doubles::default());
    assert!(r.err().message.contains("unsupported frame mode"), "{:?}", r.err());
    assert_eq!(r.err().code, "internal");

    let r = send_run(&frame::validate_frame(&fixtures::verb_component("")));
    assert!(r.err().message.contains("unsupported frame mode"), "{:?}", r.err());
    assert_eq!(r.err().code, "internal");
}

#[test]
fn validate_with_a_non_empty_input_is_internal() {
    let f = frame::outer(MODE_VALIDATE, &fixtures::verb_component(""), b"x");
    let r = Pair::get().compiler_call(&f, &Env::default(), Doubles::default());
    assert_internal(&r, "VALIDATE with an input");
    // The same component with no input compiles, so the input was the whole reason.
    assert!(Pair::get().validate(&fixtures::verb_component("")).is_ok());
}
