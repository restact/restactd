//! Out-of-memory handling in the engine, driven through the runner's heap cap (ADR-0171): the cap is the allocator
//! refusing a request, which is what a script that fills the heap chooses. Each cell names the Telegram quickjs fork
//! commit whose fix it checks. A refusal is uncatchable (ADR-0179): no catch clause runs on it, and the script never sees
//! the engine's internal "no exception" marker. The catch clauses here write a global with a store, read back through
//! `probe`, because the call's own answer is the memory limit whatever the clause did.
//! The cells that fault instead of returning a wrong value run natively under AddressSanitizer in
//! `quickjs/tests/memlimit/run.sh`.

use super::refusal_backstop_tests::probe;
use super::{run_with_heap, MIN_SCRIPT_HEAP_BYTES};

const KIB: usize = 1024;

/// Runs `script` under each heap from `from` to `to`. Panics unless the sweep saw a call the heap refused and one that
/// finished, so a cap that stopped biting turns the cell red instead of vacuously green; and panics on any run whose catch
/// clause stored to `trace` or whose child died.
fn sweep(script: &str, from: usize, to: usize, step: usize) {
    let mut seen = Vec::new();
    let mut heap = from.max(MIN_SCRIPT_HEAP_BYTES);
    while heap <= to {
        seen.push((heap, probe(script, heap, None, false, false)));
        heap += step;
    }
    let bad: Vec<String> = seen.iter().filter(|(_, a)| !a.starts_with("refused=") || !a.ends_with("trace=")).map(|(h, a)| format!("  heap {h}: {a}")).collect();
    assert!(bad.is_empty(), "the catch clause ran on a refusal, or the engine faulted:\n{}", bad.join("\n"));
    let hit = seen.iter().filter(|(_, a)| a.starts_with("refused=true")).count();
    let finished = seen.iter().filter(|(_, a)| a.starts_with("refused=false")).count();
    assert!(hit > 0 && finished > 0, "the sweep never reached the heap limit mid-call ({hit} hit it, {finished} finished)");
}

/// ecf8a87: String.prototype.normalize runs its work buffer on the runtime allocator; a refusal there
/// returned the "no exception" marker, which a catch clause received.
#[test]
fn cecf8a87_normalize_out_of_memory_never_hands_script_the_marker() {
    let script = "var trace = ''; function invoke(i){ var s='e'.repeat(200000); try { s.normalize('NFD'); } catch(e) { trace += 'C:' + typeof e; } return 'none'; }";
    sweep(script, 1200 * KIB, 4800 * KIB, 40 * KIB);
}

/// fad2647: building an error reads the pending exception to save it; with none pending that read made one up, and the
/// next eval, `new Function` or failed parse ended the call as `script-error: exception without a value`.
#[test]
fn cfad2647_script_keeps_running_after_an_error_is_built() {
    let script = "function invoke(i){ var a = new Error('x'); Error.captureStackTrace({}); \
        var b = eval('1+1'); var c = new Function('return 3')(); \
        try { JSON.parse('{'); } catch (e) { return 'ok:' + b + c + (e instanceof SyntaxError); } return 'no throw'; }";
    let out = run_with_heap(script.as_bytes(), b"", 24 * 1024 * 1024).expect("the script ran to its end");
    assert_eq!(String::from_utf8_lossy(&out), "ok:23true");
}

/// ae8e980: an atom that cannot be allocated returned the marker with nothing thrown.
#[test]
fn cae8e980_atom_out_of_memory_never_hands_script_the_marker() {
    let script = "var trace = ''; function invoke(i){ try { var keep=[]; for (var n=0;n<4000;n++){ var o={}; o['k'+n]=n; keep.push(o); } } \
        catch(e) { trace += 'C:' + typeof e; } return 'none'; }";
    sweep(script, 1024 * KIB, 2048 * KIB, 16 * KIB);
}
