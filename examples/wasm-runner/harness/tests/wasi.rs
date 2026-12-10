//! The runner's inner WASI is inert and bounded as restactd's own verb context is (ADR-0154): no
//! environment, arguments, input, files or output; clocks floored to 1 ms; the allocation caps
//! hold. A refusal is a `trap`, as it is in restactd.
use std::time::{Duration, Instant};

use wasm_runner_harness::direct::Direct;
use wasm_runner_harness::fixtures::{self, FUEL, MEMORY};
use wasm_runner_harness::frame::RunHeader;
use wasm_runner_harness::wasi_fixtures as wf;
use wasm_runner_harness::{Doubles, Env, Pair, Reply};

fn probe(input: &str) -> Reply {
    let env = fixtures::compiled(&fixtures::probe());
    Pair::get().run_envelope(&env, FUEL, MEMORY, input.as_bytes(), Doubles::default())
}

fn probe_direct(input: &str) -> Reply {
    Direct::get().run(&fixtures::probe(), input.as_bytes(), FUEL, MEMORY, Doubles::default())
}

fn text(r: &Reply) -> String {
    String::from_utf8_lossy(r.ok()).into_owned()
}

/// RUN a hand-written component and read the four-byte answer.
fn served(wasm: &[u8], what: &str) -> u64 {
    let r = Pair::get().run_envelope(&fixtures::compiled(wasm), FUEL, MEMORY, b"", Doubles::default());
    let b = r.result.unwrap_or_else(|e| panic!("{what}: expected the call to be served, got {}: {}", e.code, e.message));
    u64::from(u32::from_le_bytes(b.as_slice().try_into().unwrap_or_else(|_| panic!("{what}: answer {b:?}"))))
}

/// The call must be refused by the runner's WASI, and answered `trap`. The control (the same
/// component one step under the cap) is the caller's `served`, so a broken fixture cannot pass here.
fn refused(wasm: &[u8], what: &str) {
    let r = Pair::get().run_envelope(&fixtures::compiled(wasm), FUEL, MEMORY, b"", Doubles::default());
    match r.result {
        Err(e) => assert_eq!(e.code, "trap", "{what}: refused with {}: {}", e.code, e.message),
        Ok(b) => panic!("{what}: expected a trap, got {b:?}"),
    }
}

#[test]
fn the_environment_and_arguments_are_empty() {
    assert_eq!(text(&probe("env")), "0|0");
    assert_eq!(probe("env").result, probe_direct("env").result);
}

#[test]
fn stdin_is_at_end_of_file() {
    assert_eq!(text(&probe("stdin")), "0");
    assert_eq!(probe("stdin").result, probe_direct("stdin").result);
}

#[test]
fn stdout_and_stderr_writes_are_discarded() {
    // std writes in chunks under the caps, so any total is served; nothing is answered but the verb's own result.
    for input in ["stdout 0", "stdout 1", "stdout 100000", "stderr 100000"] {
        assert_eq!(text(&probe(input)), "true", "{input}");
    }
}

#[test]
fn an_output_write_is_served_at_its_cap_and_trapped_above() {
    // 64 KiB for `write`, `write-zeroes`; 4096 for the blocking forms: ADR-0154.
    assert_eq!(served(&wf::write(65_536), "write of 65536"), 0, "the write reports ok");
    refused(&wf::write(65_537), "write of 65537");
    assert_eq!(served(&wf::write_method("blocking-write-and-flush", 4096), "blocking write of 4096"), 0);
    refused(&wf::write_method("blocking-write-and-flush", 4097), "blocking write of 4097");
    assert_eq!(served(&wf::write_zeroes("write-zeroes", 65_536), "write-zeroes of 65536"), 0);
    refused(&wf::write_zeroes("write-zeroes", 65_537), "write-zeroes of 65537");
    let m = "blocking-write-zeroes-and-flush";
    assert_eq!(served(&wf::write_zeroes(m, 4096), "blocking zero-fill of 4096"), 0);
    refused(&wf::write_zeroes(m, 4097), "blocking zero-fill of 4097");
}

#[test]
fn check_write_advertises_the_permit_the_write_cap_enforces() {
    assert_eq!(served(&wf::check_write(), "check-write"), 65_536);
}

fn clocks(env: &Env) -> String {
    let e = fixtures::compiled(&fixtures::probe());
    let h = RunHeader { expected_sha256: e.sha256, ..RunHeader::new(&e.artifact, FUEL, MEMORY) };
    let r = Pair::get().run_in(&h, &e.artifact, b"clock", env, Doubles::default());
    text(&r)
}

#[test]
fn clocks_are_floored_to_one_millisecond() {
    // `wall|monotonic|monotonic resolution`. The outer clock reads 1,234,567 ns and reports a 1 ns
    // resolution, so the 1 ms floor and the 1 ms resolution can only come from the runner.
    let env = Env { wall_ns: 1_700_000_000_123_456_789, mono_ns: 1_234_567, tick_ns: 0, mono_resolution_ns: 1, ..Env::default() };
    assert_eq!(clocks(&env), "1700000000123000000|1000000|1000000");
}

#[test]
fn the_floor_holds_just_under_on_and_just_over_a_millisecond_boundary() {
    for (wall, mono, want) in [
        (1_700_000_000_000_999_999u64, 999_999u64, "1700000000000000000|0|1000000"),
        (1_700_000_000_001_000_000, 1_000_000, "1700000000001000000|1000000|1000000"),
        (1_700_000_000_001_000_001, 5_999_999, "1700000000001000000|5000000|1000000"),
    ] {
        let env = Env { wall_ns: wall, mono_ns: mono, tick_ns: 0, mono_resolution_ns: 1, ..Env::default() };
        assert_eq!(clocks(&env), want, "wall {wall} mono {mono}");
    }
}

#[test]
fn successive_clock_reads_are_whole_milliseconds() {
    // With the outer clock ticking 250 us per read, every reading the verb sees is a whole ms.
    let env = Env { wall_ns: 1_700_000_000_000_123_456, mono_ns: 77_345_678, tick_ns: 250_000, ..Env::default() };
    for _ in 0..3 {
        let out = clocks(&env);
        let parts: Vec<u64> = out.split('|').map(|p| p.parse().expect("a number")).collect();
        assert!(parts.iter().all(|n| n % 1_000_000 == 0), "{out}");
    }
}

#[test]
fn random_is_served_at_the_cap_and_refused_above() {
    let ok = probe("random 65536");
    assert_eq!(text(&ok).len(), 2 * 65_536);
    assert_eq!(probe("random 65537").err().code, "trap");
    assert_eq!(text(&probe("insecure-random 65536")).len(), 2 * 65_536);
    assert_eq!(probe("insecure-random 65537").err().code, "trap");
    assert_eq!(served(&wf::random(65_536, false), "random(65536)"), 65_536);
    refused(&wf::random(65_537, false), "random(65537)");
    assert_eq!(served(&wf::random(65_536, true), "insecure random(65536)"), 65_536);
    refused(&wf::random(65_537, true), "insecure random(65537)");
    refused(&wf::random(u64::MAX, false), "random(u64::MAX)");
}

#[test]
fn random_comes_from_the_outer_interface() {
    // The same outer seed gives the same bytes a restactd-shaped engine hands a verb.
    for cmd in ["random 32", "insecure-random 32"] {
        let (p, d) = (probe(cmd), probe_direct(cmd));
        assert_eq!(text(&p).len(), 64, "{cmd}");
        assert_eq!(p.result, d.result, "{cmd}");
    }
}

#[test]
fn random_u64_comes_from_the_outer_interface() {
    // getrandom on wasip2 draws only from `get-random-u64`; the secure and insecure streams are
    // seeded differently outside, so a swap or an inner generator shows.
    for cmd in ["random-u64 3", "insecure-random-u64 3", "insecure-seed"] {
        let (p, d) = (probe(cmd), probe_direct(cmd));
        assert_eq!(p.result, d.result, "{cmd}");
    }
    assert_ne!(text(&probe("random-u64 3")), text(&probe("insecure-random-u64 3")));
}

#[test]
fn an_instant_wait_goes_through_one_outer_subscription_and_waits() {
    // The outer base is 10 s: an instant forwarded as a duration would wait about 10 s, not 300 ms.
    let env = Env { mono_ns: 10_000_000_000, ..Env::default() };
    let e = fixtures::compiled(&fixtures::probe());
    let h = RunHeader { expected_sha256: e.sha256, ..RunHeader::new(&e.artifact, FUEL, MEMORY) };
    let started = Instant::now();
    let r = Pair::get().run_in(&h, &e.artifact, b"poll-until 300", &env, Doubles::default());
    let took = started.elapsed();
    assert_eq!(text(&r), "ok");
    assert_eq!(r.trace.of("clock.subscribe-").len(), 1, "{:?}", r.trace);
    assert!(took >= Duration::from_millis(250), "the wait did not wait: {took:?}");
    assert!(took < Duration::from_secs(3), "the instant was not measured against the outer clock: {took:?}");
}

#[test]
fn an_instant_wait_ends_when_the_outer_wait_does() {
    let env = Env { wait_clamp_ns: Some(100_000_000), ..Env::default() };
    let e = fixtures::compiled(&fixtures::probe());
    let h = RunHeader { expected_sha256: e.sha256, ..RunHeader::new(&e.artifact, FUEL, MEMORY) };
    let started = Instant::now();
    let r = Pair::get().run_in(&h, &e.artifact, b"poll-until 5000", &env, Doubles::default());
    assert_eq!(text(&r), "ok");
    assert_eq!(r.trace.of("clock.subscribe-").len(), 1, "{:?}", r.trace);
    assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
}

#[test]
fn a_clock_wait_goes_through_the_outer_clock_and_actually_waits() {
    let started = Instant::now();
    let r = probe("poll 300");
    let took = started.elapsed();
    assert_eq!(text(&r), "ok");
    // The outer double saw the subscription with the verb's own duration.
    assert_eq!(r.trace.of("clock."), vec!["clock.subscribe-duration(300000000)"]);
    assert!(took >= Duration::from_millis(280), "the wait did not wait: {took:?}");
}

#[test]
fn a_wait_ends_when_the_outer_wait_does() {
    // The outer clamps a subscription to the host's deadline (100 ms here); the verb asks for 5 s.
    // A runner that waited on anything but the outer pollable would still sleep the full 5 s.
    let env = Env { wait_clamp_ns: Some(100_000_000), ..Env::default() };
    let e = fixtures::compiled(&fixtures::probe());
    let h = RunHeader { expected_sha256: e.sha256, ..RunHeader::new(&e.artifact, FUEL, MEMORY) };
    let started = Instant::now();
    let r = Pair::get().run_in(&h, &e.artifact, b"poll 5000", &env, Doubles::default());
    assert_eq!(text(&r), "ok");
    assert_eq!(r.trace.of("clock."), vec!["clock.subscribe-duration(5000000000)"]);
    assert!(started.elapsed() < Duration::from_secs(3), "the wait outlived the outer wait: {:?}", started.elapsed());
}

#[test]
fn a_poll_over_the_list_cap_traps_and_one_under_it_is_served() {
    // Each lent copy counts against the handle cap, which the live handles share, so the list cap
    // itself is refused by the handle cap during the lift. One past it is refused by the list check
    // before the lift, which a pair run cannot tell from the handle cap's refusal; the runner's own
    // test of `poll_cap` pins the cap and its text.
    assert_eq!(served(&wf::nested_poll(9_000), "poll over 9000 copies of one borrow"), 9_000);
    refused(&wf::nested_poll(10_000), "poll over 10000 copies of one borrow");
    refused(&wf::nested_poll(10_001), "poll over 10001 copies of one borrow");
    refused(&wf::nested_poll(1_000_000), "poll over 1,000,000 copies of one borrow");
    assert_eq!(served(&wf::poll_list(9_000), "poll over 9000 own pollables"), 9_000);
    refused(&wf::poll_list(10_001), "poll over 10001 own pollables");
}

#[test]
fn live_handles_are_capped_per_store() {
    // One handle of the store's own counts against the cap: 9,999 are served and 10,000 refused.
    let _ = served(&wf::own_resources(9_999), "9999 component-defined handles");
    refused(&wf::own_resources(10_000), "10000 component-defined handles");
    let _ = served(&wf::handles(9_999), "9999 stdout handles");
    refused(&wf::handles(10_000), "10000 stdout handles");
}

#[test]
fn exit_answers_as_restactd_answers() {
    for cmd in ["exit 0", "exit 3"] {
        let (p, d) = (probe(cmd), probe_direct(cmd));
        assert_eq!(d.err().code, "trap", "restactd's engine answers {cmd} as a trap");
        assert_eq!(p.err().code, "trap", "{cmd}");
    }
}

#[test]
fn there_are_no_preopened_directories_and_no_file_opens() {
    assert_eq!(text(&probe("preopens")), "0");
    for path in ["/", ".", "/etc/passwd", "../x"] {
        assert_eq!(text(&probe(&format!("open {path}"))), "false", "{path}");
    }
}
