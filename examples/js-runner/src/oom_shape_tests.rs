//! A property table that cannot grow because the heap is full is a catchable out-of-memory, never a fault in
//! the collector (stackumi/restactd#1878). The failing allocation is the shape's own realloc: the out-of-memory
//! error object it throws can run the GC, which must find the half-grown shape still on the GC list.
//!
//! Each case runs in a child process, so a SIGSEGV is a red assertion naming the case, not a dead harness.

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

/// Child half: runs the script in `OOM_SHAPE_SCRIPT` and prints the answer on a marked line.
#[test]
#[ignore]
fn oom_shape_child() {
    let Ok(script) = std::env::var("OOM_SHAPE_SCRIPT") else { return };
    let out = match run(script.as_bytes(), b"") {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) => format!("error:{}:{}", e.code, e.message),
    };
    println!("OOM_SHAPE_RESULT={out}");
}

/// The child's answer, or a description of how it died. No core dump is written.
fn answer(script: &str) -> String {
    let out = Command::new("sh")
        .args(["-c", "ulimit -c 0; exec \"$0\" --exact oom_shape_tests::oom_shape_child --ignored --nocapture"])
        .arg(std::env::current_exe().unwrap())
        .env("OOM_SHAPE_SCRIPT", script)
        .stderr(Stdio::null())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    match text.lines().find_map(|l| l.strip_prefix("OOM_SHAPE_RESULT=")) {
        Some(a) => a.to_string(),
        None => format!("child died without an answer ({:?})", out.status),
    }
}

/// Same growth, but the answer is what the catch clause received: a refused atom-table growth once threw nothing,
/// so the catch bound the internal "no exception" marker (typeof 'unknown') and reading `e.name` faulted.
fn assign_catch_value_script(filler: usize) -> String {
    format!(
        "function invoke(i){{ var f='x'.repeat({filler}); var o={{}}; try {{ for(var k=0;k<400000;k++) o['k'+k]=k; return 'filled'; }} \
         catch(e) {{ return typeof e + ':' + e.name; }} }}"
    )
}

#[test]
fn json_parse_of_200k_keys_at_the_default_heap_answers_out_of_memory() {
    assert_eq!(answer(&json_script(200_000)), "threw:InternalError");
}

/// The fault needs the shape realloc, not the property array, to be the refused allocation, so only some key
/// counts hit it; a sweep covers the windows.
#[test]
fn json_parse_key_count_sweep_never_faults_the_collector() {
    let bad: Vec<String> = (200_000..=240_000)
        .step_by(2_000)
        .filter_map(|n| {
            let a = answer(&json_script(n));
            (a != "threw:InternalError").then(|| format!("{n} keys: {a}"))
        })
        .collect();
    assert!(bad.is_empty(), "every case must be a catchable out-of-memory: {bad:#?}");
}

/// Measured on the unfixed engine: the faulting window is about 0.5 MB wide, near 8.9 to 9.5 MB of filler.
#[test]
fn plain_property_stores_to_400k_keys_never_fault_the_collector() {
    let bad: Vec<String> = [9_000_000, 9_150_000, 9_300_000]
        .into_iter()
        .filter_map(|k| {
            let a = answer(&assign_script(k));
            (a != "threw:InternalError").then(|| format!("filler {k}: {a}"))
        })
        .collect();
    assert!(bad.is_empty(), "every case must be a catchable out-of-memory: {bad:#?}");
}

/// The failing allocation is the atom table's growth, which has no context to throw from; measured on the
/// unfixed engine, the window is about 4.2 to 5.05 MB of filler.
#[test]
fn a_refused_atom_table_growth_is_a_catchable_out_of_memory() {
    let bad: Vec<String> = [4_300_000, 4_600_000, 4_900_000]
        .into_iter()
        .filter_map(|k| {
            let a = answer(&assign_catch_value_script(k));
            (a != "object:InternalError").then(|| format!("filler {k}: {a}"))
        })
        .collect();
    assert!(bad.is_empty(), "the catch clause must receive the out-of-memory error: {bad:#?}");
}
