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
    let b = r.result.unwrap_or_else(|e| panic!("{what}: expected ok, got {}: {}", e.code, e.message));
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

fn clocks(env: &Env) -> String {
    let e = fixtures::compiled(&fixtures::probe());
    let h = RunHeader { expected_sha256: e.sha256, ..RunHeader::new(&e.artifact, FUEL, MEMORY) };
    text(&Pair::get().run_in(&h, &e.artifact, b"clock", env, Doubles::default()))
}

#[test]
fn wasi_inert_env_stdio_preopens_and_exit() {
    assert_eq!(text(&probe("env")), "0|0");
    assert_eq!(probe("env").result, probe_direct("env").result);
    assert_eq!(text(&probe("stdin")), "0");
    assert_eq!(probe("stdin").result, probe_direct("stdin").result);

    // std writes in chunks under the caps, so any total is served; nothing is answered but the verb's own result.
    for input in ["stdout 0", "stdout 1", "stdout 100000", "stderr 100000"] {
        assert_eq!(text(&probe(input)), "true", "{input}");
    }

    assert_eq!(text(&probe("preopens")), "0");
    for path in ["/", ".", "/etc/passwd", "../x"] {
        assert_eq!(text(&probe(&format!("open {path}"))), "false", "{path}");
    }

    for cmd in ["exit 0", "exit 3"] {
        let (p, d) = (probe(cmd), probe_direct(cmd));
        assert_eq!(d.err().code, "trap", "{cmd}");
        assert_eq!(p.err().code, "trap", "{cmd}");
    }
}

#[test]
fn wasi_write_and_random_caps_and_outer_sources() {
    // Output write caps + check-write permit.
    // 64 KiB for `write`, `write-zeroes`; 4096 for the blocking forms: ADR-0154.
    assert_eq!(served(&wf::write(65_536), "write 65536"), 0);
    refused(&wf::write(65_537), "write 65537");
    assert_eq!(served(&wf::write_method("blocking-write-and-flush", 4096), "blocking write 4096"), 0);
    refused(&wf::write_method("blocking-write-and-flush", 4097), "blocking write 4097");
    assert_eq!(served(&wf::write_zeroes("write-zeroes", 65_536), "write-zeroes 65536"), 0);
    refused(&wf::write_zeroes("write-zeroes", 65_537), "write-zeroes 65537");
    let m = "blocking-write-zeroes-and-flush";
    assert_eq!(served(&wf::write_zeroes(m, 4096), "blocking zero-fill 4096"), 0);
    refused(&wf::write_zeroes(m, 4097), "blocking zero-fill 4097");
    assert_eq!(served(&wf::check_write(), "check-write"), 65_536);

    // Random caps and outer-source parity.
    assert_eq!(text(&probe("random 65536")).len(), 2 * 65_536);
    assert_eq!(probe("random 65537").err().code, "trap");
    assert_eq!(text(&probe("insecure-random 65536")).len(), 2 * 65_536);
    assert_eq!(probe("insecure-random 65537").err().code, "trap");
    assert_eq!(served(&wf::random(65_536, false), "random(65536)"), 65_536);
    refused(&wf::random(65_537, false), "random(65537)");
    assert_eq!(served(&wf::random(65_536, true), "insecure random(65536)"), 65_536);
    refused(&wf::random(65_537, true), "insecure random(65537)");
    refused(&wf::random(u64::MAX, false), "random(u64::MAX)");

    // The same outer seed gives the same bytes a restactd-shaped engine hands a verb.
    for cmd in ["random 32", "insecure-random 32"] {
        let (p, d) = (probe(cmd), probe_direct(cmd));
        assert_eq!(text(&p).len(), 64, "{cmd}");
        assert_eq!(p.result, d.result, "{cmd}");
    }
    // getrandom on wasip2 draws only from `get-random-u64`; the secure and insecure streams are
    // seeded differently outside, so a swap or an inner generator shows.
    for cmd in ["random-u64 3", "insecure-random-u64 3", "insecure-seed"] {
        assert_eq!(probe(cmd).result, probe_direct(cmd).result, "{cmd}");
    }
    assert_ne!(text(&probe("random-u64 3")), text(&probe("insecure-random-u64 3")));
}

#[test]
fn wasi_clocks_floor_and_wait_subscriptions() {
    // 1 ms flooring and boundaries.
    for (wall, mono, want) in [
        // `wall|monotonic|monotonic resolution`. The outer clock reads 1,234,567 ns and reports a 1 ns
        // resolution, so the 1 ms floor and the 1 ms resolution can only come from the runner.
        (1_700_000_000_123_456_789u64, 1_234_567u64, "1700000000123000000|1000000|1000000"),
        (1_700_000_000_000_999_999, 999_999, "1700000000000000000|0|1000000"),
        (1_700_000_000_001_000_000, 1_000_000, "1700000000001000000|1000000|1000000"),
        (1_700_000_000_001_000_001, 5_999_999, "1700000000001000000|5000000|1000000"),
    ] {
        let env = Env { wall_ns: wall, mono_ns: mono, tick_ns: 0, mono_resolution_ns: 1, ..Env::default() };
        assert_eq!(clocks(&env), want, "wall {wall} mono {mono}");
    }

    // With the outer clock ticking 250 us per read, every reading the verb sees is a whole ms.
    let env = Env { wall_ns: 1_700_000_000_000_123_456, mono_ns: 77_345_678, tick_ns: 250_000, ..Env::default() };
    for _ in 0..3 {
        let out = clocks(&env);
        let parts: Vec<u64> = out.split('|').map(|p| p.parse().expect("number")).collect();
        assert!(parts.iter().all(|n| n % 1_000_000 == 0), "{out}");
    }

    // Instant & duration waits (unclamped and clamped).
    let e = fixtures::compiled(&fixtures::probe());
    let h = RunHeader { expected_sha256: e.sha256, ..RunHeader::new(&e.artifact, FUEL, MEMORY) };

    // The outer base is 10 s: an instant forwarded as a duration would wait about 10 s, not 300 ms.
    let env_base = Env { mono_ns: 10_000_000_000, ..Env::default() };
    let started = Instant::now();
    let r = Pair::get().run_in(&h, &e.artifact, b"poll-until 300", &env_base, Doubles::default());
    let took = started.elapsed();
    assert_eq!(text(&r), "ok");
    assert_eq!(r.trace.of("clock.subscribe-").len(), 1);
    assert!(took >= Duration::from_millis(250) && took < Duration::from_secs(3), "{took:?}");

    // The outer clamps a subscription to the host's deadline (100 ms here); the verb asks for 5 s.
    // A runner that waited on anything but the outer pollable would still sleep the full 5 s.
    let env_clamp = Env { wait_clamp_ns: Some(100_000_000), ..Env::default() };
    let started = Instant::now();
    let r = Pair::get().run_in(&h, &e.artifact, b"poll-until 5000", &env_clamp, Doubles::default());
    assert_eq!(text(&r), "ok");
    assert_eq!(r.trace.of("clock.subscribe-").len(), 1);
    assert!(started.elapsed() < Duration::from_secs(3));

    let started = Instant::now();
    let r = probe("poll 300");
    let took = started.elapsed();
    assert_eq!(text(&r), "ok");
    // The outer double saw the subscription with the verb's own duration.
    assert_eq!(r.trace.of("clock."), vec!["clock.subscribe-duration(300000000)"]);
    assert!(took >= Duration::from_millis(280), "{took:?}");

    let started = Instant::now();
    let r = Pair::get().run_in(&h, &e.artifact, b"poll 5000", &env_clamp, Doubles::default());
    assert_eq!(text(&r), "ok");
    assert_eq!(r.trace.of("clock."), vec!["clock.subscribe-duration(5000000000)"]);
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[test]
fn wasi_poll_list_and_live_handle_caps() {
    // Each lent copy counts against the handle cap, which the live handles share, so the list cap
    // itself is refused by the handle cap during the lift. One past it is refused by the list check
    // before the lift, which a pair run cannot tell from the handle cap's refusal; the runner's own
    // test of `poll_cap` pins the cap and its text.
    assert_eq!(served(&wf::nested_poll(9_000), "poll 9000 copies"), 9_000);
    refused(&wf::nested_poll(10_000), "poll 10000 copies");
    refused(&wf::nested_poll(10_001), "poll 10001 copies");
    refused(&wf::nested_poll(1_000_000), "poll 1,000,000 copies");
    assert_eq!(served(&wf::poll_list(9_000), "poll 9000 own"), 9_000);
    refused(&wf::poll_list(10_001), "poll 10001 own");

    let _ = served(&wf::own_resources(9_999), "9999 own handles");
    refused(&wf::own_resources(10_000), "10000 own handles");
    // One handle of the store's own counts against the cap: 9,999 are served and 10,000 refused.
    let _ = served(&wf::handles(9_999), "9999 stdout handles");
    refused(&wf::handles(10_000), "10000 stdout handles");
}
