//! Out-of-memory handling in the engine, driven through the runner's heap cap (ADR-0171): the cap
//! is the allocator refusing a request, which is what a script that fills the heap chooses. Each cell
//! names the Telegram quickjs fork commit whose fix it checks. A script must never catch an
//! out-of-memory failure, or see the engine's internal "no exception" marker as a value; an
//! uncatchable failure ends the call as `memory-limit`.
//! The cells that fault instead of returning a wrong value run natively under AddressSanitizer in
//! `quickjs/tests/memlimit/run.sh`.

use super::{run_with_heap, InvocationError, MIN_SCRIPT_HEAP_BYTES};

const KIB: usize = 1024;

/// Runs `script` under each heap from `from` to `to`. Panics unless the sweep saw both a call that hit
/// the heap limit (the script reports `caught:<typeof>` or the call is refused) and one that finished
/// (`none`), so a cap that stopped biting turns the cell red instead of vacuously green.
fn sweep(script: &str, from: usize, to: usize, step: usize) -> Vec<(usize, Result<String, InvocationError>)> {
    let mut seen = Vec::new();
    let mut heap = from.max(MIN_SCRIPT_HEAP_BYTES);
    while heap <= to {
        let r = run_with_heap(script.as_bytes(), b"", heap).map(|b| String::from_utf8_lossy(&b).into_owned());
        seen.push((heap, r));
        heap += step;
    }
    let hit = seen.iter().filter(|(_, r)| r.as_ref().map_or(true, |t| t.starts_with("caught:"))).count();
    let finished = seen.iter().filter(|(_, r)| r.as_ref().is_ok_and(|t| t == "none")).count();
    assert!(hit > 0 && finished > 0, "the sweep never reached the heap limit mid-call ({hit} hit it, {finished} finished)");
    seen
}

fn assert_marker_never_seen(seen: &[(usize, Result<String, InvocationError>)]) {
    for (heap, r) in seen {
        match r {
            Ok(text) => assert_ne!(text, "caught:unknown", "heap {heap}: script received the engine's no-exception marker"),
            Err(e) => assert_eq!(e.code, "memory-limit", "heap {heap}: {}", e.message),
        }
    }
}

/// ecf8a87: String.prototype.normalize runs its work buffer on the runtime allocator; a refusal there
/// returned the "no exception" marker, which a catch clause received.
#[test]
fn cecf8a87_normalize_out_of_memory_never_hands_script_the_marker() {
    let script = "function invoke(i){ var s='e'.repeat(200000); try { s.normalize('NFD'); } catch(e) { return 'caught:'+typeof e; } return 'none'; }";
    assert_marker_never_seen(&sweep(script, 1200 * KIB, 4800 * KIB, 40 * KIB));
}

/// ae8e980: an atom that cannot be allocated returned the marker with nothing thrown.
#[test]
fn cae8e980_atom_out_of_memory_never_hands_script_the_marker() {
    let script = "function invoke(i){ try { var keep=[]; for (var n=0;n<4000;n++){ var o={}; o['k'+n]=n; keep.push(o); } } \
        catch(e) { return 'caught:'+typeof e; } return 'none'; }";
    assert_marker_never_seen(&sweep(script, 1024 * KIB, 2048 * KIB, 16 * KIB));
}
