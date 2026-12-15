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
    assert_eq!(p, d, "{what}: runner={p}, restactd={d}");
    (p, d)
}

// C1: a mistyped filesystem member is refused where restactd refuses it.
fn both_refuse_naming(wasm: &[u8], import: &str, what: &str) {
    let want = Direct::get().precheck(wasm).err().unwrap_or_else(|| panic!("{what}: restactd accepts it"));
    assert_eq!(want.code, "disallowed-import", "{what}: {}", want.message);
    assert!(want.message.contains(&disallowed_import_message(import)), "{what}: {}", want.message);
    match Pair::get().validate(wasm) {
        Err(e) => {
            assert_eq!(e.code, "disallowed-import", "{what}: {}", e.message);
            assert_eq!(e.message, want.message, "{what}");
        }
        Ok(_) => panic!("{what}: VALIDATE accepted what restactd refuses"),
    }
}

fn importing_member(instance: &str, members: &str) -> Vec<u8> {
    fixtures::verb_component(&format!(r#"(import "{instance}" (instance {members}))"#))
}

/// restactd's linker caps a random read at 64 KiB and a write at 64 KiB (blocking forms 4096),
/// which `Direct` does not model, so these two cells compare with the controls under the cap and
/// pin `trap` above it.
fn trap_in_start(wasm: &[u8], what: &str) {
    let r = on_runner(wasm);
    assert_eq!(outcome(&r), "trap", "{what}: {}", outcome(&r));
}

#[test]
fn mistyped_filesystem_members_are_refused_naming_instance_like_restactd() {
    let cases: &[(&str, &str, &str, &str)] = &[
        (
            "get-directories: func()",
            "wasi:filesystem/preopens@0.2.0",
            r#"(export "get-directories" (func))"#,
            "wasi:filesystem/preopens@0.2.0 (function 'get-directories')",
        ),
        (
            "get-directories: func(u32) -> u32",
            "wasi:filesystem/preopens@0.2.0",
            r#"(export "get-directories" (func (param "x" u32) (result u32)))"#,
            "wasi:filesystem/preopens@0.2.0 (function 'get-directories')",
        ),
        (
            "filesystem-error-code: func()",
            "wasi:filesystem/types@0.2.0",
            r#"(export "filesystem-error-code" (func))"#,
            "wasi:filesystem/types@0.2.0 (function 'filesystem-error-code')",
        ),
        (
            "[method]descriptor.read-via-stream",
            "wasi:filesystem/types@0.2.0",
            r#"(export "descriptor" (type $d (sub resource))) (export "[method]descriptor.read-via-stream" (func (param "self" (borrow $d)) (result u32)))"#,
            "wasi:filesystem/types@0.2.0 (function '[method]descriptor.read-via-stream')",
        ),
    ];
    for &(label, inst, members, named) in cases {
        both_refuse_naming(&importing_member(inst, members), named, label);
    }
}

#[test]
fn start_function_exit_and_caps_parity() {
    // I1: a failure in the start function answers as it does in restactd, which classifies every
    // instantiation error and falls back to trap.
    let (p, d) = same(&wf::exit_ok(Mode::Start), "exit(ok) in start");
    assert_eq!((p.as_str(), d.as_str()), ("trap", "trap"));

    same(&wf::random_in(Mode::Start, 65_536, false), "random at cap in start");
    trap_in_start(&wf::random_in(Mode::Start, 65_537, false), "random over cap in start");

    same(&wf::handles_in(Mode::Start, 9_999), "9999 handles in start");
    let (_, d) = same(&wf::handles_in(Mode::Start, 10_000), "10000 handles in start");
    assert_eq!(d, "trap");

    same(&wf::write_method_in(Mode::Start, "write", 65_536), "write at cap in start");
    trap_in_start(&wf::write_method_in(Mode::Start, "write", 65_537), "write over cap in start");
}

#[test]
fn poll_order_table_cap_stream_drop_and_splice_parity() {
    // I2: `poll` answers in the order of the pollables' parents, not of the list.
    let (p, d) = same(&wf::poll_order(), "poll([subscribe(stderr), subscribe(stdout)])");
    // Two ready entries, listed [1, 0] because stdout was opened first.
    assert_eq!(d, "ok [2, 1, 0, 0]", "{p}");

    for n in [4_999u32, 5_000, 5_001] {
        // I3: pollables hold a parent entry, so they and their streams count and drop as restactd's do.
        let (_, d) = same(&wf::clock_pollables(n), &format!("{n} live subscribe-duration pollables"));
        if n == 5_000 {
            assert!(d.starts_with("ok"), "{d}");
        } else if n == 5_001 {
            assert_eq!(d, "trap");
        }
    }

    for which in [Std::Stdout, Std::Stderr, Std::Stdin] {
        // Control: the legal order, pollable first, is served by both.
        let (p, _) = same(&wf::drop_stream(which, true), &format!("{which:?}: pollable first"));
        assert!(p.starts_with("ok"), "{which:?}: {p}");
        let (_, d) = same(&wf::drop_stream(which, false), &format!("{which:?}: stream first"));
        assert_eq!(d, "trap", "{which:?}");
    }

    // I4: a splice of nothing is served.
    for blocking in [false, true] {
        let (p, d) = same(&wf::splice(blocking, 0), &format!("splice 0, blocking={blocking}"));
        assert_eq!(d, "ok [0, 0, 0, 0]");
        assert_eq!(p, d);
        let (_, d) = same(&wf::splice(blocking, 5), &format!("splice 5, blocking={blocking}"));
        assert_ne!(d, "ok [0, 0, 0, 0]");
    }
}

#[test]
fn stepped_memory_growth_and_clock_churn_parity() {
    let count = |r: &Reply| u32::from_le_bytes(r.ok().try_into().expect("four bytes"));

    for (label, wasm, want) in [
        ("7900 one-page steps", fixtures::grow_in_steps(7_900), 7_900u32),
        ("from 255 pages", fixtures::grow_in_steps_from(255, 8_192 - 255), 8_192 - 255),
        ("from 127 pages", fixtures::grow_in_steps_from(127, 8_192 - 127), 8_192 - 127),
        ("by size+1", fixtures::grow_by_size_plus_one(), 13),
    ] {
        // The runner grows memory by doubling and copying, so its peak depends on where the verb starts.
        // Growing a page at a time, 255 and 127 pages are the starts whose last doubling peaks highest under
        // the 512 MiB cap (about 2024 MiB), so a declared maximum below that stops them early.
        // Growing by `memory.size + 1` from one page is the true worst case, about 2046.9 MiB: just under
        // 4 x the cap, so a declared maximum of 2048 MiB stops it one grow short.
        // C2: growth in single pages reaches what restactd serves.
        // 7,900 pages is about 494 MiB, under the 512 MiB cap both sides are given.
        let env = fixtures::compiled(&wasm);
        let runner = Pair::get().run_envelope(&env, FUEL, MAX_INNER_MEMORY, b"", Doubles::default());
        let restactd = Direct::get().run(&wasm, b"", FUEL, MAX_INNER_MEMORY, Doubles::default());
        assert_eq!(count(&restactd), want, "{label}: restactd");
        assert_eq!(count(&runner), count(&restactd), "{label}: runner");
    }

    let (_, d) = same(&wf::clock_churn(12_000), "12000 subscribe-and-drop cycles");
    assert!(d.starts_with("ok"), "{d}");
}
