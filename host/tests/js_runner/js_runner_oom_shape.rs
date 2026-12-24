//! A refused allocation while the heap is full ends the call as `memory-limit` and the runner stays sound: a failing
//! shape realloc must leave the GC object list intact, and a refused atom-table growth or bytecode-atom read must end
//! the call, not hand the catch clause the internal "no exception" marker (restact/restactd#1878). The refusal is
//! uncatchable (ADR-0179), so no catch clause in these scripts runs.
//!
//! Which allocation is refused depends on the heap in use, so each script holds a filler string of a chosen size
//! first (or the caller's input carries the padding). Each range is a sweep that brackets a window measured on the
//! real runner without the matching fix, so a shift in allocation sizes cannot make a cell pass without
//! reaching the refusal. Skipped when the runner is not built; a panic under `RESTACT_REQUIRE_JS=1`.
use crate::js_runner_support;
use js_runner_support::{run, shared, Opts, Outcome};

/// Cyclic garbage the script allocates after the refusal, enough to run the collector (it never runs: the refusal ends the call).
const GC_PRESSURE: &str = "var g=[]; for(var q=0;q<30000;q++){ var c={}; c.c=c; g.push(c); } return 'ok';";

/// Grows one object to 400k keys through plain stores.
fn assign(filler: usize) -> String {
    format!(
        "function invoke(i){{ var f='x'.repeat({filler}); var o={{}}; \
         try {{ for(var j=0;j<400000;j++) o['k'+j]=j; }} catch(e) {{ log('caught'); }} o=null; {GC_PRESSURE} }}"
    )
}

/// JSON.parse of a 200k-key object text built in script.
fn json_parse(filler: usize) -> String {
    format!(
        "function invoke(i){{ var f='x'.repeat({filler}); var t='{{'; \
         for(var b=0;b<2000;b++){{ var p=[]; for(var j=0;j<100;j++) p.push('\"k'+(b*100+j)+'\":1'); t+=p.join(',')+','; }} \
         t+='\"z\":1}}'; p=null; t.charCodeAt(0); try {{ JSON.parse(t); }} catch(e) {{ log('caught'); }} t=null; {GC_PRESSURE} }}"
    )
}

/// Grows one object to 400k keys through plain stores and answers 'ok' only when the catch clause got an object.
/// `typeof` and the null test are the reads that allocate nothing on a full heap.
fn assign_catch_value(filler: usize) -> String {
    format!(
        "function invoke(i){{ var f='x'.repeat({filler}); var o={{}}; \
         try {{ for(var j=0;j<400000;j++) o['k'+j]=j; return 'filled'; }} \
         catch(e) {{ log('caught'); return 'no'; }} }}"
    )
}

/// Fills the heap until a growth is refused and caught, then loads a lazy bytecode builtin on the still-full
/// heap: it must load or throw an error object.
fn lazy_builtin(builtin: &str, filler: usize) -> String {
    format!(
        "function invoke(i){{ var f='x'.repeat({filler}); var o={{}}; \
         try {{ for(var j=0;j<400000;j++) o['k'+j]=j; }} catch(e) {{}} \
         try {{ {builtin}; return 'ok'; }} catch(e2) {{ return e2 !== null && typeof e2 === 'object' ? 'ok' : 'no'; }} }}"
    )
}

/// A verb that only parses its input: the heap is filled by the caller's request, not by the script.
const PARSE_INPUT: &str =
    "function invoke(i){ try { JSON.parse(i); return 'ok'; } catch(e) { log('caught'); return 'no'; } }";

/// `["x" * pad, {200k keys}]`: the padding moves the heap level at which the object's tables outgrow the heap.
fn padded_object_input(pad: usize) -> Vec<u8> {
    let mut s = String::with_capacity(pad + 200_000 * 12 + 16);
    s.push_str("[\"");
    s.extend(std::iter::repeat_n('x', pad));
    s.push_str("\",{");
    for k in 0..200_000 {
        s.push_str(&format!("\"k{k}\":1,"));
    }
    s.push_str("\"z\":1}]");
    s.into_bytes()
}

/// The runner's answer to a refusal: the fixed memory-limit error, whatever the script's catch clauses say.
fn refused(o: &Outcome) -> bool {
    matches!(o, Outcome::Returned(s) if s.contains("memory-limit") && s.contains("script heap limit exceeded"))
}

fn assert_clean(
    name: &str,
    fillers: impl Iterator<Item = usize>,
    make: impl Fn(usize) -> String,
    input: impl Fn(usize) -> Vec<u8>,
) {
    let Some(sh) = shared() else { return };
    let bad: Vec<String> = fillers
        .filter_map(|k| {
            let opts = Opts { fuel: 40_000_000_000, input: input(k), ..Opts::default() };
            let r = run(sh, &make(k), &opts);
            // The catch clause logs; a log is a call, so only the native probe tells a stop at the next call from a stop at the catch.
            (!refused(&r.outcome) || r.logged("caught")).then(|| {
                let text = format!("{:?}", r.outcome);
                format!("step {k}: {}", text.rsplit("Caused by:").next().unwrap_or_default().replace("\n", " "))
            })
        })
        .collect();
    assert!(bad.is_empty(), "{name}: the call must end memory-limit, the runner sound: {bad:#?}");
}

fn no_input(_: usize) -> Vec<u8> {
    Vec::new()
}

/// Measured without the shape fix: every filler from 0 to 1.2 MB faults.
fn plain_stores_that_outgrow_the_heap_end_memory_limit() {
    assert_clean("assign", (0..=SWEEP_A).step_by(100_000), assign, no_input);
}

/// Measured without the shape fix: every filler from 4.8 to 5.2 MB faults.
fn json_parse_that_outgrows_the_heap_ends_memory_limit() {
    assert_clean("json", (SWEEP_J.0..=SWEEP_J.1).step_by(100_000), json_parse, no_input);
}

/// Guard: the harness and scripts are sound where nothing is refused, so a red above is the refusal, not the script.
fn the_same_scripts_with_room_to_spare_return_ok() {
    let Some(sh) = shared() else { return };
    let opts = Opts { fuel: 40_000_000_000, ..Opts::default() };
    for (name, s) in [
        ("assign", assign(0).replace("400000", "1000")),
        ("json", json_parse(0).replace("b<2000", "b<10")),
        ("lazy builtin", lazy_builtin("Iterator.zip([[1]])", 0).replace("400000", "1000")),
    ] {
        let r = run(sh, &s, &opts);
        assert!(
            matches!(&r.outcome, Outcome::Returned(o) if o.contains("U8(111), U8(107)")),
            "{name}: {:?}",
            r.outcome
        );
    }
}

/// A refused atom-table growth ends the call; the catch clause never gets the internal "no exception" marker or any value.
/// Measured without the atom fix: every filler from 2.5 to 3.1 MB.
fn a_refused_atom_table_growth_ends_memory_limit_without_running_the_catch_clause() {
    assert_clean("assign, catch value", (SWEEP_C.0..=SWEEP_C.1).step_by(100_000), assign_catch_value, no_input);
}

/// Array.fromAsync, Iterator.zip and Iterator.zipKeyed load from bytecode on first use, and the load reads
/// atoms with an allocator that cannot throw. The filler sits just under the heap cap, so the load fits for some
/// fillers and is refused for others: it answers the script's value or the memory limit, never a trap or a value from the
/// catch clause. The sweep must cross the cap, but the filler, not the load, is the refused allocation; the guard for a
/// failed load is `lazy_builtin_load_allocation_failure` in `quickjs/tests/memlimit/memlimit-asan.c`, which refuses every
/// allocation of each first use.
fn a_lazy_builtin_that_cannot_load_for_want_of_heap_ends_memory_limit() {
    let Some(sh) = shared() else { return };
    for builtin in ["Iterator.zip([[1]])", "Iterator.zipKeyed({a:[1]})", "Array.fromAsync([1])"] {
        let seen: Vec<(usize, bool, bool)> = (LAZY.0..=LAZY.1)
            .step_by(100_000)
            .map(|k| {
                let src = format!("function invoke(i){{ var f='x'.repeat({k}); try {{ {builtin}; return 'loaded'; }} catch(e2) {{ log('caught'); return 'caught:' + typeof e2; }} }}");
                let r = run(sh, &src, &Opts { fuel: 40_000_000_000, ..Opts::default() });
                (k, refused(&r.outcome) && !r.logged("caught"), !r.logged("caught") && matches!(&r.outcome, Outcome::Returned(s) if s.contains("U8(108), U8(111)")))
            })
            .collect();
        let bad: Vec<_> = seen.iter().filter(|(_, r, l)| !r && !l).collect();
        assert!(bad.is_empty(), "{builtin} must load or end memory-limit: {bad:?}");
        assert!(
            seen.iter().any(|s| s.1) && seen.iter().any(|s| s.2),
            "{builtin}: the sweep must cross the cap: {seen:?}"
        );
    }
}

/// The caller's input alone reaches both the shape fault (padding of 2.4 to 2.6 MB) and the atom growth (2.95 to 3.05 MB)
/// in a verb that only parses it.
fn a_verb_that_parses_its_input_ends_memory_limit_when_the_input_fills_the_heap() {
    assert_clean(
        "parse input",
        (SWEEP_I.0..=SWEEP_I.1).step_by(50_000),
        |_| PARSE_INPUT.to_string(),
        padded_object_input,
    );
}

const SWEEP_A: usize = 1_300_000;
const SWEEP_J: (usize, usize) = (4_700_000, 5_300_000);
const SWEEP_C: (usize, usize) = (2_400_000, 3_200_000);
/// Fillers that bracket the 24 MiB script heap for a lazy builtin's load.
const LAZY: (usize, usize) = (23_000_000, 25_200_000);
const SWEEP_I: (usize, usize) = (2_300_000, 3_100_000);

#[test]
fn js_runner_oom_shape_batch_01() {
    batch!(
        plain_stores_that_outgrow_the_heap_end_memory_limit,
        json_parse_that_outgrows_the_heap_ends_memory_limit,
        the_same_scripts_with_room_to_spare_return_ok,
        a_refused_atom_table_growth_ends_memory_limit_without_running_the_catch_clause,
        a_lazy_builtin_that_cannot_load_for_want_of_heap_ends_memory_limit,
        a_verb_that_parses_its_input_ends_memory_limit_when_the_input_fills_the_heap,
    );
}
