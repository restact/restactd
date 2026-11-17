//! The engine's own heap cap, checked natively where the wasm store limiter does not exist: if
//! `set_memory_limit` became a no-op the bomb below would run to its bound.

use super::{run, run_with_heap, SCRIPT_HEAP_BYTES};

const MIB: usize = 1024 * 1024;

/// Retain 1 MiB chunks up to `bound`, catch the allocation failure, then keep running and report
/// the count reached and the error text.
const BOMB: &[u8] = br#"function invoke(i) {
    var a = [], err = "";
    try {
        for (var n = 0; n < 64; n++) { a.push(new Uint8Array(1048576).fill(1)); }
    } catch (e) { err = String(e); }
    var kept = a.length;
    a = null;
    return kept + "|" + err;
}"#;

fn bomb(heap: Option<usize>) -> (usize, String) {
    let out = match heap {
        Some(h) => run_with_heap(BOMB, b"", h),
        None => run(BOMB, b""),
    }
    .unwrap_or_else(|e| panic!("the bomb must be caught in-script, got {e:?}"));
    let out = String::from_utf8(out).unwrap();
    let (n, err) = out.split_once('|').expect("count|error");
    (n.parse().unwrap(), err.to_string())
}

#[test]
fn default_heap_stops_the_bomb_below_the_cap_with_a_catchable_oom() {
    let (n, err) = bomb(None);
    let cap_chunks = SCRIPT_HEAP_BYTES / MIB;
    assert!((16..cap_chunks).contains(&n), "reached {n} chunks, expected 16..{cap_chunks}");
    assert!(err.contains("out of memory"), "caught error was {err:?}");
}

#[test]
fn explicit_smaller_heap_tracks_the_cap_it_was_given() {
    let (n, err) = bomb(Some(8 * MIB));
    assert!((4..8).contains(&n), "reached {n} chunks, expected 4..8");
    assert!(err.contains("out of memory"), "caught error was {err:?}");
}
