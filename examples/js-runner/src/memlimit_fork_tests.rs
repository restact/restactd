//! Out-of-memory handling in the engine, driven through the runner's heap cap (ADR-0171): the cap
//! is the allocator refusing a request, which is what a script that fills the heap chooses. Each cell
//! names the Telegram quickjs fork commit whose fix it checks. An out-of-memory failure is
//! uncatchable (ADR-0179), so it ends the call as `memory-limit`; a script must never see the engine's internal "no
//! exception" marker as a value, and no catch clause of the script runs on a refusal.
//! The cells that fault instead of returning a wrong value run natively under AddressSanitizer in
//! `quickjs/tests/memlimit/run.sh`.

use super::{run_with_heap, InvocationError, MIN_SCRIPT_HEAP_BYTES};
use std::process::{Command, Stdio};

const KIB: usize = 1024;

/// A red cell dies by SIGABRT or SIGSEGV; `ulimit -c 0` stops the core file but systemd-coredump still logs the crash, so the
/// child makes itself non-dumpable.
#[cfg(target_os = "linux")]
fn no_core_record() {
    extern "C" {
        fn prctl(option: std::ffi::c_int, ...) -> std::ffi::c_int;
    }
    const PR_SET_DUMPABLE: std::ffi::c_int = 4;
    // SAFETY: PR_SET_DUMPABLE takes one integer argument; the others are ignored and passed as zero.
    unsafe {
        prctl(PR_SET_DUMPABLE, 0 as std::ffi::c_ulong, 0 as std::ffi::c_ulong, 0 as std::ffi::c_ulong, 0 as std::ffi::c_ulong);
    }
}

#[cfg(not(target_os = "linux"))]
fn no_core_record() {}

/// Child half: runs the script in `MEMLIMIT_SCRIPT` under the heap in `MEMLIMIT_HEAP` and prints the answer on a
/// marked line.
#[test]
#[ignore]
fn memlimit_child() {
    no_core_record();
    let (Ok(script), Ok(heap)) = (std::env::var("MEMLIMIT_SCRIPT"), std::env::var("MEMLIMIT_HEAP")) else { return };
    let heap: usize = heap.parse().unwrap_or(MIN_SCRIPT_HEAP_BYTES);
    let out = match run_with_heap(script.as_bytes(), b"", heap) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) => format!("error:{}:{}", e.code, e.message),
    };
    println!("MEMLIMIT_RESULT={out}");
}

/// One call in a child process with core dumps off, so a fault is a red assertion naming the heap instead of a
/// dead harness. A child that died answers `crash:<status>`.
fn answer(script: &str, heap: usize) -> Result<String, InvocationError> {
    let out = Command::new("sh")
        .args(["-c", "ulimit -c 0; exec \"$0\" --exact memlimit_fork_tests::memlimit_child --ignored --nocapture"])
        .arg(std::env::current_exe().unwrap())
        .env("MEMLIMIT_SCRIPT", script)
        .env("MEMLIMIT_HEAP", heap.to_string())
        .stderr(Stdio::null())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let Some(a) = text.lines().find_map(|l| l.strip_prefix("MEMLIMIT_RESULT=")) else {
        return Ok(format!("crash:{:?}", out.status));
    };
    match a.strip_prefix("error:").and_then(|e| e.split_once(':')) {
        Some((code, message)) => Err(InvocationError { code: code.to_string(), message: message.to_string() }),
        None => Ok(a.to_string()),
    }
}

/// Runs `script` under each heap from `from` to `to`. Panics unless the sweep saw both a call that hit
/// the heap limit (the script reports `caught:<typeof>` or the call is refused) and one that finished
/// (`none`), so a cap that stopped biting turns the cell red instead of vacuously green.
fn sweep(script: &str, from: usize, to: usize, step: usize) -> Vec<(usize, Result<String, InvocationError>)> {
    let mut seen = Vec::new();
    let mut heap = from.max(MIN_SCRIPT_HEAP_BYTES);
    while heap <= to {
        seen.push((heap, answer(script, heap)));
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
            Ok(text) => {
                assert!(!text.starts_with("crash:"), "heap {heap}: the engine faulted ({text})");
                assert_ne!(text, "caught:unknown", "heap {heap}: script received the engine's no-exception marker");
            }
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
    let script = "function invoke(i){ try { var keep=[]; for (var n=0;n<4000;n++){ var o={}; o['k'+n]=n; keep.push(o); } } \
        catch(e) { return 'caught:'+typeof e; } return 'none'; }";
    let seen = sweep(script, 1024 * KIB, 2048 * KIB, 16 * KIB);
    assert_marker_never_seen(&seen);
    // The refusal is uncatchable, so the script's catch never answers: a call is either finished or the memory limit.
    for (heap, r) in &seen {
        match r {
            Ok(t) => assert_eq!(t, "none", "heap {heap}: the catch clause ran on an uncatchable refusal ({t})"),
            Err(e) => assert_eq!(e.message, "script heap limit exceeded", "heap {heap}: {}", e.message),
        }
    }
}
