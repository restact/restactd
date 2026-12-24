//! The engine's own heap cap, checked natively where the wasm store limiter does not exist: if the cap became a no-op
//! the cells below would run to their bound. A refusal is uncatchable (ADR-0179), so a script cannot report how far
//! it got; the cap is bracketed instead by scripts that retain a fixed number of one-MiB chunks: below the cap the call
//! answers, at it the call ends `memory-limit` whether or not the script wrapped the loop in a try.

use super::refusal_backstop_tests::probe;
use super::{run, run_with_heap, SCRIPT_HEAP_BYTES};

const MIB: usize = 1024 * 1024;

/// Retains `chunks` one-MiB chunks and answers how many it holds.
fn retain(chunks: usize) -> String {
    format!(
        "function invoke(i) {{ var a = []; for (var n = 0; n < {chunks}; n++) {{ a.push(new Uint8Array(1048576).fill(1)); }} return 'kept ' + a.length; }}"
    )
}

fn answer(script: &str, heap: Option<usize>) -> Result<String, String> {
    let out = match heap {
        Some(h) => run_with_heap(script.as_bytes(), b"", h),
        None => run(script.as_bytes(), b""),
    };
    out.map(|b| String::from_utf8(b).unwrap()).map_err(|e| format!("{}: {}", e.code, e.message))
}

#[test]
fn default_heap_stops_the_bomb_below_the_cap() {
    let cap_chunks = SCRIPT_HEAP_BYTES / MIB;
    assert_eq!(answer(&retain(16), None).as_deref(), Ok("kept 16"), "16 chunks fit under the {cap_chunks} MiB cap");
    let over =
        answer(&retain(cap_chunks), None).expect_err("the cap's worth of chunks plus the engine's own heap cannot fit");
    assert!(over.starts_with("memory-limit:"), "{over}");
}

#[test]
fn explicit_smaller_heap_tracks_the_cap_it_was_given() {
    assert_eq!(answer(&retain(4), Some(8 * MIB)).as_deref(), Ok("kept 4"), "4 chunks fit under 8 MiB");
    let over = answer(&retain(8), Some(8 * MIB)).expect_err("8 chunks cannot fit under 8 MiB");
    assert!(over.starts_with("memory-limit:"), "{over}");
}

/// The same allocation under a try/catch is not recoverable: the catch clause never runs (its store to a global is read back
/// by the probe, since the call's answer is the memory limit either way), and the call ends `memory-limit`.
#[test]
fn a_try_catch_around_the_bomb_does_not_catch_the_refusal() {
    let script = "var trace = ''; function invoke(i) { var a = [], err = ''; try { for (var n = 0; n < 64; n++) { a.push(new Uint8Array(1048576).fill(1)); } } catch (e) { trace += 'C'; err = String(e); } return 'caught:' + err; }";
    for heap in [SCRIPT_HEAP_BYTES, 8 * MIB] {
        assert_eq!(probe(script, heap, None, false, false), "refused=true tripped=false trace=", "heap {heap}");
        let got = answer(script, Some(heap)).expect_err("a refusal the script could catch would answer 'caught:...'");
        assert!(got.starts_with("memory-limit:"), "{heap}: {got}");
    }
}
