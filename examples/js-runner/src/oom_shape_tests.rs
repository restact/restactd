//! A refused allocation while the heap is full ends the call as `memory-limit` and never faults the engine: no
//! crash in the collector, no thrown nothing, no script running on a half-built structure (restact/restactd#1878).
//! The error is uncatchable (ADR-0179), so the catch clauses in these scripts must never run. Three engine paths are
//! covered: the shape's own realloc (its error object can run the GC, which must find the half-grown shape on the GC
//! list), the atom table's growth, and the atom read from built-in bytecode when a lazy builtin such as `Iterator.zip`
//! loads.
//!
//! Each case runs in a child process, so a SIGSEGV or an abort is a red assertion naming the case, not a dead
//! harness. The filler ranges bracket windows measured on the engine without the matching fix; a sweep keeps
//! some cases inside the window if an allocation size moves.

use super::run;
use std::process::{Command, Stdio};

/// Builds an N-key JSON text in script and parses it; the parsed object's shape outgrows the default heap.
fn json_script(keys: usize) -> String {
    let chunks = keys / 100;
    format!(
        "function invoke(i){{ var t='{{'; for(var b=0;b<{chunks};b++){{ var p=[]; for(var j=0;j<100;j++) p.push('\"k'+(b*100+j)+'\":1'); \
         t+=p.join(',')+','; }} t+='\"z\":1}}'; p=null; t.charCodeAt(0); \
         try {{ JSON.parse(t); return 'parsed'; }} catch(e) {{ return 'threw:'+e.name; }} }}"
    )
}

/// The same growth through plain property stores, so a fix special-cased to JSON.parse cannot pass.
fn assign_script(filler: usize) -> String {
    format!(
        "function invoke(i){{ var f='x'.repeat({filler}); var o={{}}; try {{ for(var k=0;k<400000;k++) o['k'+k]=k; return 'filled'; }} \
         catch(e) {{ return 'threw:'+e.name; }} }}"
    )
}

/// The same growth with a catch clause that answers what it received. The refusal is uncatchable, so the clause never
/// runs; if it did, the call would answer with its value instead of the memory limit.
fn assign_catch_value_script(filler: usize) -> String {
    format!(
        "function invoke(i){{ var f='x'.repeat({filler}); var o={{}}; try {{ for(var k=0;k<400000;k++) o['k'+k]=k; return 'filled'; }} \
         catch(e) {{ return e !== null && typeof e === 'object' ? 'object:' + e.name : 'bad:' + typeof e; }} }}"
    )
}

/// Holds a filler string that brings the heap close to its cap, then loads a lazy bytecode builtin: the load either
/// fits, or its allocation is the refusal and the call ends as the memory limit. The catch clause never runs.
fn lazy_builtin_script(filler: usize, builtin: &str) -> String {
    format!(
        "function invoke(i){{ var f='x'.repeat({filler}); \
         try {{ {builtin}; return 'loaded'; }} catch(e2) {{ return 'caught:' + typeof e2; }} }}"
    )
}

/// Parses the caller's input, which is all a benign verb does; the input alone fills the heap.
const PARSE_INPUT_SCRIPT: &str =
    "function invoke(i){ try { JSON.parse(i); return 'parsed'; } catch(e) { return e !== null && typeof e === 'object' ? 'threw:' + e.name : 'bad:' + typeof e; } }";

/// `["x" * pad, {n keys}]`: the padding moves the heap level at which the object's tables outgrow the heap.
fn padded_object_input(pad: usize, keys: usize) -> Vec<u8> {
    let mut s = String::with_capacity(pad + keys * 12 + 16);
    s.push_str("[\"");
    s.extend(std::iter::repeat_n('x', pad));
    s.push_str("\",{");
    for k in 0..keys {
        s.push_str(&format!("\"k{k}\":1,"));
    }
    s.push_str("\"z\":1}]");
    s.into_bytes()
}

/// Child half: runs the script in `OOM_SHAPE_SCRIPT` on the input in the file `OOM_SHAPE_INPUT` (an environment
/// string is too small) and prints the answer on a marked line.
#[test]
#[ignore]
fn oom_shape_child() {
    let Ok(script) = std::env::var("OOM_SHAPE_SCRIPT") else { return };
    let input = std::env::var("OOM_SHAPE_INPUT").ok().and_then(|p| std::fs::read(p).ok()).unwrap_or_default();
    let out = match run(script.as_bytes(), &input) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) => format!("error:{}:{}", e.code, e.message),
    };
    println!("OOM_SHAPE_RESULT={out}");
}

fn spawn_child(script: &str, input_file: Option<&std::path::Path>) -> String {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "ulimit -c 0; exec \"$0\" --exact oom_shape_tests::oom_shape_child --ignored --nocapture"])
        .arg(std::env::current_exe().unwrap())
        .env("OOM_SHAPE_SCRIPT", script)
        .stderr(Stdio::null());
    if let Some(p) = input_file {
        cmd.env("OOM_SHAPE_INPUT", p);
    }
    let out = cmd.output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    match text.lines().find_map(|l| l.strip_prefix("OOM_SHAPE_RESULT=")) {
        Some(a) => a.to_string(),
        None => format!("child died without an answer ({:?})", out.status),
    }
}

/// The child's answer, or a description of how it died. No core dump is written.
fn answer(script: &str) -> String {
    spawn_child(script, None)
}

/// As `answer`, with the request input handed over through a file removed afterwards.
fn answer_with_input(script: &str, input: &[u8], tag: &str) -> String {
    let path = std::env::temp_dir().join(format!("oom-shape-{}-{tag}.json", std::process::id()));
    std::fs::write(&path, input).unwrap();
    let a = spawn_child(script, Some(&path));
    let _ = std::fs::remove_file(&path);
    a
}

fn bad_cases(fillers: impl Iterator<Item = usize>, want: impl Fn(&str) -> bool, make: impl Fn(usize) -> String) -> Vec<String> {
    fillers
        .filter_map(|k| {
            let a = answer(&make(k));
            (!want(&a)).then(|| format!("filler {k}: {a}"))
        })
        .collect()
}

/// What the call answers when the heap refuses: the runner's fixed memory-limit error.
const REFUSED: &str = "error:memory-limit:script heap limit exceeded";

#[test]
fn json_parse_of_200k_keys_at_the_default_heap_ends_memory_limit() {
    assert_eq!(answer(&json_script(200_000)), REFUSED);
}

/// The fault needs the shape realloc, not the property array, to be the refused allocation, so only some key
/// counts hit it; a sweep covers the windows.
#[test]
fn json_parse_key_count_sweep_never_faults_the_collector() {
    let bad: Vec<String> = (200_000..=240_000)
        .step_by(2_000)
        .filter_map(|n| {
            let a = answer(&json_script(n));
            (a != REFUSED).then(|| format!("{n} keys: {a}"))
        })
        .collect();
    assert!(bad.is_empty(), "every case must end memory-limit, none faulting: {bad:#?}");
}

/// Measured without the shape fix: the faulting window is about 0.5 MB wide, near 8.9 to 9.5 MB of filler.
#[test]
fn plain_property_stores_to_400k_keys_never_fault_the_collector() {
    let bad = bad_cases((8_800_000..=9_600_000).step_by(50_000), |a| a == REFUSED, assign_script);
    assert!(bad.is_empty(), "every case must end memory-limit, none faulting: {bad:#?}");
}

/// The failing allocation is the atom table's growth, which has no context to throw from; measured without the
/// atom fix, the window is about 4.2 to 5.05 MB of filler.
#[test]
fn a_refused_atom_table_growth_ends_memory_limit_without_running_the_catch_clause() {
    let bad = bad_cases((4_100_000..=5_100_000).step_by(50_000), |a| a == REFUSED, assign_catch_value_script);
    assert!(bad.is_empty(), "the call must end memory-limit, the catch clause never running: {bad:#?}");
}

/// Array.fromAsync, Iterator.zip and Iterator.zipKeyed are bytecode loaded on first use, and the load reads atoms
/// with an allocator that cannot throw. The sweep puts the filler just under the cap, so the load is the allocation
/// that fits for some fillers and the one refused for others: it answers `loaded` or the memory limit, never a fault, a
/// caught value or the "no exception" marker, and a failed load releases its arguments (it aborts the child at
/// teardown otherwise). The exact failing position is covered by the C cell in
/// `quickjs/tests/memlimit/memlimit-asan.c`, which this sweep cannot steer to.
#[test]
fn a_lazy_builtin_that_cannot_load_for_want_of_heap_ends_memory_limit() {
    for builtin in ["Iterator.zip([[1]])", "Iterator.zipKeyed({a:[1]})", "Array.fromAsync([1])"] {
        let seen: Vec<(usize, String)> = (LAZY_SWEEP.0..=LAZY_SWEEP.1).step_by(LAZY_STEP).map(|k| (k, answer(&lazy_builtin_script(k, builtin)))).collect();
        let bad: Vec<String> = seen.iter().filter(|(_, a)| a != "loaded" && a != REFUSED).map(|(k, a)| format!("filler {k}: {a}")).collect();
        assert!(bad.is_empty(), "{builtin} must load or end memory-limit: {bad:#?}");
        assert!(
            seen.iter().any(|(_, a)| a == REFUSED) && seen.iter().any(|(_, a)| a == "loaded"),
            "{builtin}: the sweep must cross the cap (some fillers load, some are refused): {seen:#?}"
        );
    }
}

/// A caller's input alone reaches the shape fault (small padding) and the atom growth (about 1 MB of padding) in a
/// verb that only parses it; each ends memory-limit.
#[test]
fn a_verb_that_parses_its_input_ends_memory_limit_when_the_input_fills_the_heap() {
    let pads = (0..=300_000).step_by(50_000).chain((800_000..=1_200_000).step_by(50_000));
    let bad: Vec<String> = pads
        .filter_map(|pad| {
            let a = answer_with_input(PARSE_INPUT_SCRIPT, &padded_object_input(pad, 200_000), &format!("pad{pad}"));
            (a != REFUSED).then(|| format!("pad {pad}: {a}"))
        })
        .collect();
    assert!(bad.is_empty(), "the input must end memory-limit, none faulting: {bad:#?}");
}

/// Fillers (bytes of one string) that bracket the 24 MiB default heap's cap for a lazy builtin's load.
const LAZY_SWEEP: (usize, usize) = (23_000_000, 25_200_000);
const LAZY_STEP: usize = 100_000;
