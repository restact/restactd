//! The runner's inert WASI answers what restactd's engine answers (`Direct`), wherever `Direct` can
//! express the case: import typing at VALIDATE, start-function failures, `poll` order, pollable
//! parents and the table and handle caps, `splice` of nothing, and memory growth in steps.
use wasm_runner_harness::direct::Direct;
use wasm_runner_harness::fixtures::{self, FUEL, MEMORY};
use wasm_runner_harness::frame::{disallowed_import_message, MAX_INNER_MEMORY};
use wasm_runner_harness::wasi_fixtures::{self as wf, Mode, Std};
use wasm_runner_harness::{Doubles, Pair, Reply};

/// What a call answered, as the two sides can be compared: the output bytes, or the error code.
fn outcome(r: &Reply) -> String {
    match &r.result {
        Ok(b) => format!("ok {b:?}"),
        Err(e) => e.code.clone(),
    }
}

fn on_runner(wasm: &[u8]) -> Reply {
    Pair::get().run_envelope(&fixtures::compiled(wasm), FUEL, MEMORY, b"", Doubles::default())
}

fn on_restactd(wasm: &[u8]) -> Reply {
    Direct::get().run(wasm, b"", FUEL, MEMORY, Doubles::default())
}

/// The runner's answer, which must equal restactd's; both are returned for a guard on the oracle.
fn same(wasm: &[u8], what: &str) -> (String, String) {
    let (p, d) = (outcome(&on_runner(wasm)), outcome(&on_restactd(wasm)));
    assert_eq!(p, d, "{what}: the runner answered {p}, restactd answers {d}");
    (p, d)
}

// C1: a mistyped filesystem member is refused where restactd refuses it.

fn both_refuse_naming(wasm: &[u8], import: &str, what: &str) {
    let want = Direct::get().precheck(wasm).err().unwrap_or_else(|| panic!("{what}: restactd accepts it; the cell would prove nothing"));
    assert_eq!(want.code, "disallowed-import", "{what}: {}", want.message);
    let named = disallowed_import_message(import);
    assert!(want.message.contains(&named), "{what}: restactd's message: {}", want.message);
    match Pair::get().validate(wasm) {
        Err(e) => {
            assert_eq!(e.code, "disallowed-import", "{what}: {}", e.message);
            assert_eq!(e.message, want.message, "{what}: the runner and restactd word the refusal differently");
        }
        Ok(_) => panic!("{what}: VALIDATE accepted a component restactd refuses"),
    }
}

fn importing_member(instance: &str, members: &str) -> Vec<u8> {
    fixtures::verb_component(&format!(r#"(import "{instance}" (instance {members}))"#))
}

#[test]
fn a_zero_result_get_directories_is_refused_naming_the_instance() {
    let n = "wasi:filesystem/preopens@0.2.0";
    both_refuse_naming(&importing_member(n, r#"(export "get-directories" (func))"#), &format!("{n} (function 'get-directories')"), "get-directories: func()");
}

#[test]
fn a_wrong_typed_get_directories_is_refused_naming_the_instance() {
    let n = "wasi:filesystem/preopens@0.2.0";
    let m = r#"(export "get-directories" (func (param "x" u32) (result u32)))"#;
    both_refuse_naming(&importing_member(n, m), &format!("{n} (function 'get-directories')"), "get-directories: func(u32) -> u32");
}

#[test]
fn a_zero_result_filesystem_error_code_is_refused_naming_the_instance() {
    let n = "wasi:filesystem/types@0.2.0";
    both_refuse_naming(&importing_member(n, r#"(export "filesystem-error-code" (func))"#), &format!("{n} (function 'filesystem-error-code')"), "filesystem-error-code: func()");
}

#[test]
fn a_mistyped_descriptor_method_is_refused_naming_the_instance() {
    let n = "wasi:filesystem/types@0.2.0";
    let m = r#"(export "descriptor" (type $d (sub resource)))
        (export "[method]descriptor.read-via-stream" (func (param "self" (borrow $d)) (result u32)))"#;
    both_refuse_naming(&importing_member(n, m), &format!("{n} (function '[method]descriptor.read-via-stream')"), "[method]descriptor.read-via-stream: func(self) -> u32");
}

// I1: a failure in the start function answers as it does in restactd, which classifies every
// instantiation error and falls back to trap.

#[test]
fn exit_in_a_start_function_answers_as_restactd_answers() {
    let (p, d) = same(&wf::exit_ok(Mode::Start), "exit(ok) in start");
    assert_eq!(d, "trap");
    assert_eq!(p, "trap");
}

/// restactd's linker caps a random read at 64 KiB and a write at 64 KiB (blocking forms 4096),
/// which `Direct` does not model, so these two cells compare with the controls under the cap and
/// pin `trap` above it.
fn trap_in_start(wasm: &[u8], what: &str) {
    let r = on_runner(wasm);
    assert_eq!(outcome(&r), "trap", "{what}: the runner answered {}", outcome(&r));
}

#[test]
fn an_over_cap_random_in_a_start_function_answers_trap() {
    same(&wf::random_in(Mode::Start, 65_536, false), "random at the cap in start");
    trap_in_start(&wf::random_in(Mode::Start, 65_537, false), "random over the cap in start");
}

#[test]
fn the_handle_cap_in_a_start_function_answers_as_restactd_answers() {
    same(&wf::handles_in(Mode::Start, 9_999), "9999 handles in start");
    let (_, d) = same(&wf::handles_in(Mode::Start, 10_000), "10000 handles in start");
    assert_eq!(d, "trap", "restactd refuses the 10,000th handle");
}

#[test]
fn an_over_cap_write_in_a_start_function_answers_trap() {
    same(&wf::write_method_in(Mode::Start, "write", 65_536), "a write at the cap in start");
    trap_in_start(&wf::write_method_in(Mode::Start, "write", 65_537), "a write over the cap in start");
}

// I2: `poll` answers in the order of the pollables' parents, not of the list.

#[test]
fn poll_answers_in_restactds_order() {
    let wasm = wf::poll_order();
    let (p, d) = same(&wasm, "poll([subscribe(stderr), subscribe(stdout)])");
    // Two ready entries, listed [1, 0] because stdout was opened first.
    assert_eq!(d, "ok [2, 1, 0, 0]", "restactd's order: {p}");
}

// I3: pollables hold a parent entry, so they and their streams count and drop as restactd's do.

#[test]
fn clock_pollables_hit_the_table_cap_where_restactd_does() {
    for n in [4_999u32, 5_000, 5_001] {
        same(&wf::clock_pollables(n), &format!("{n} live subscribe-duration pollables"));
    }
    let (_, under) = same(&wf::clock_pollables(5_000), "5000 live pollables");
    let (_, over) = same(&wf::clock_pollables(5_001), "5001 live pollables");
    assert!(under.starts_with("ok"), "restactd serves 5000: {under}");
    assert_eq!(over, "trap", "restactd refuses 5001");
}

#[test]
fn dropping_a_stream_that_has_a_live_pollable_answers_as_restactd_answers() {
    for which in [Std::Stdout, Std::Stderr, Std::Stdin] {
        // Control: the legal order, pollable first, is served by both.
        let (p, _) = same(&wf::drop_stream(which, true), &format!("{which:?}: pollable dropped first"));
        assert!(p.starts_with("ok"), "{which:?}: the control is refused: {p}");
        let (_, d) = same(&wf::drop_stream(which, false), &format!("{which:?}: stream dropped under a live pollable"));
        assert_eq!(d, "trap", "{which:?}: restactd refuses a drop with a child");
    }
}

// I4: a splice of nothing is served.

#[test]
fn splice_of_zero_bytes_answers_ok_zero_like_restactd() {
    for blocking in [false, true] {
        let (p, d) = same(&wf::splice(blocking, 0), &format!("splice of 0, blocking {blocking}"));
        assert_eq!(d, "ok [0, 0, 0, 0]", "restactd answers ok(0)");
        assert_eq!(p, d);
    }
}

#[test]
fn splice_of_bytes_from_the_empty_stdin_answers_as_restactd_answers() {
    for blocking in [false, true] {
        let (_, d) = same(&wf::splice(blocking, 5), &format!("splice of 5, blocking {blocking}"));
        assert_ne!(d, "ok [0, 0, 0, 0]", "the control must not be an ok(0)");
    }
}

// C2: growth in single pages reaches what restactd serves.

#[test]
fn growth_in_one_page_steps_is_served_as_far_as_restactd_serves_it() {
    // 7,900 pages is about 494 MiB, under the 512 MiB cap both sides are given.
    let wasm = fixtures::grow_in_steps(7_900);
    let cap = MAX_INNER_MEMORY;
    let env = fixtures::compiled(&wasm);
    let runner = Pair::get().run_envelope(&env, FUEL, cap, b"", Doubles::default());
    let restactd = Direct::get().run(&wasm, b"", FUEL, cap, Doubles::default());
    let count = |r: &Reply| u32::from_le_bytes(r.ok().try_into().expect("four bytes"));
    assert_eq!(count(&restactd), 7_900, "restactd serves every step");
    assert_eq!(count(&runner), count(&restactd), "the runner stopped serving growth early");
}

// The runner grows memory by doubling and copying, so its peak depends on where the verb starts.
// Growing a page at a time, 255 and 127 pages are the starts whose last doubling peaks highest under
// the 512 MiB cap (about 2024 MiB), so a declared maximum below that stops them early.
fn growth_from(start: u32) {
    let attempts = 8_192 - start;
    let wasm = fixtures::grow_in_steps_from(start, attempts);
    let env = fixtures::compiled(&wasm);
    let runner = Pair::get().run_envelope(&env, FUEL, MAX_INNER_MEMORY, b"", Doubles::default());
    let restactd = Direct::get().run(&wasm, b"", FUEL, MAX_INNER_MEMORY, Doubles::default());
    let count = |r: &Reply| u32::from_le_bytes(r.ok().try_into().expect("four bytes"));
    assert_eq!(count(&restactd), attempts, "restactd serves every step from {start} pages");
    assert_eq!(count(&runner), count(&restactd), "the runner stopped serving growth early from {start} pages");
}

#[test]
fn growth_from_255_pages_is_served_as_far_as_restactd_serves_it() {
    growth_from(255);
}

#[test]
fn growth_from_127_pages_is_served_as_far_as_restactd_serves_it() {
    growth_from(127);
}

// Growing by `memory.size + 1` from one page is the true worst case, about 2046.9 MiB: just under
// 4 x the cap, so a declared maximum of 2048 MiB stops it one grow short.
#[test]
fn growth_by_size_plus_one_is_served_as_far_as_restactd_serves_it() {
    let wasm = fixtures::grow_by_size_plus_one();
    let env = fixtures::compiled(&wasm);
    let runner = Pair::get().run_envelope(&env, FUEL, MAX_INNER_MEMORY, b"", Doubles::default());
    let restactd = Direct::get().run(&wasm, b"", FUEL, MAX_INNER_MEMORY, Doubles::default());
    let count = |r: &Reply| u32::from_le_bytes(r.ok().try_into().expect("four bytes"));
    assert_eq!(count(&restactd), 13, "restactd serves every grow");
    assert_eq!(count(&runner), count(&restactd), "the runner stopped serving size+1 growth early");
}

#[test]
fn subscribing_and_dropping_clock_pollables_never_fills_the_table() {
    let (_, d) = same(&wf::clock_churn(12_000), "12000 subscribe-and-drop cycles with one live pollable");
    assert!(d.starts_with("ok"), "restactd serves it: {d}");
}
