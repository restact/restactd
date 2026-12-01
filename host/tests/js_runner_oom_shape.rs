//! A script whose object outgrows the heap cap gets a catchable out-of-memory, and the runner stays sound
//! afterwards: the failing shape realloc used to leave the GC object list corrupt, so the instance trapped
//! (out-of-bounds memory access) in the collector or at teardown (stackumi/restactd#1878).
//!
//! Which allocation is refused depends on the heap in use, so each script holds a filler string of a chosen
//! size first. The ranges sit inside windows measured on the real runner where the unfixed runner traps (the
//! `assign` windows are about 1.2 MB wide, the `json` ones 0.55 MB), so a refusal landing elsewhere can't
//! turn these into passes by luck. Skipped when the runner is not built; a panic under `RESTACT_REQUIRE_JS=1`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod js_runner_support;
use js_runner_support::{run, shared, Opts, Outcome};

/// After the refusal is caught the script allocates cyclic garbage, enough to run the collector.
const GC_PRESSURE: &str = "var g=[]; for(var q=0;q<30000;q++){ var c={}; c.c=c; g.push(c); } return 'ok';";

/// Grows one object to 400k keys through plain stores.
fn assign(filler: usize) -> String {
    format!(
        "function invoke(i){{ var f='x'.repeat({filler}); var o={{}}; \
         try {{ for(var j=0;j<400000;j++) o['k'+j]=j; }} catch(e) {{}} o=null; {GC_PRESSURE} }}"
    )
}

/// JSON.parse of a 200k-key object text built in script.
fn json_parse(filler: usize) -> String {
    format!(
        "function invoke(i){{ var f='x'.repeat({filler}); var t='{{'; \
         for(var b=0;b<2000;b++){{ var p=[]; for(var j=0;j<100;j++) p.push('\"k'+(b*100+j)+'\":1'); t+=p.join(',')+','; }} \
         t+='\"z\":1}}'; p=null; t.charCodeAt(0); try {{ JSON.parse(t); }} catch(e) {{}} t=null; {GC_PRESSURE} }}"
    )
}

/// Grows one object to 400k keys through plain stores and answers 'ok' only when the catch clause got an object (typeof is the one read that allocates nothing on a full heap).
fn assign_catch_value(filler: usize) -> String {
    format!(
        "function invoke(i){{ var f='x'.repeat({filler}); var o={{}}; \
         try {{ for(var j=0;j<400000;j++) o['k'+j]=j; return 'filled'; }} catch(e) {{ return typeof e === 'object' ? 'ok' : 'no'; }} }}"
    )
}

fn assert_clean(name: &str, fillers: impl Iterator<Item = usize>, make: fn(usize) -> String) {
    let Some(sh) = shared() else { return };
    let opts = Opts { fuel: 40_000_000_000, ..Opts::default() };
    let bad: Vec<String> = fillers
        .filter_map(|k| match run(sh, &make(k), &opts).outcome {
            Outcome::Returned(s) if s.contains("U8(111), U8(107)") => None,
            other => {
                let text = format!("{other:?}");
                Some(format!("filler {k}: {}", text.rsplit("Caused by:").next().unwrap_or_default().replace("\\n", " ")))
            }
        })
        .collect();
    assert!(bad.is_empty(), "{name}: the runner must survive a refused property-table growth: {bad:#?}");
}

#[test]
fn plain_stores_that_outgrow_the_heap_leave_the_runner_sound() {
    assert_clean("assign", (0..=1_000_000).step_by(200_000), assign);
}

#[test]
fn json_parse_that_outgrows_the_heap_leaves_the_runner_sound() {
    assert_clean("json", (4_800_000..=5_200_000).step_by(100_000), json_parse);
}

/// Guard: the harness and scripts are sound where nothing is refused, so a red above is the refusal, not the script.
#[test]
fn the_same_scripts_with_room_to_spare_return_ok() {
    let Some(sh) = shared() else { return };
    let opts = Opts { fuel: 40_000_000_000, ..Opts::default() };
    for (name, s) in [
        ("assign", assign(0).replace("400000", "1000")),
        ("json", json_parse(0).replace("b<2000", "b<10")),
    ] {
        let r = run(sh, &s, &opts);
        assert!(matches!(&r.outcome, Outcome::Returned(o) if o.contains("U8(111), U8(107)")), "{name}: {:?}", r.outcome);
    }
}

/// A refused atom-table growth threw nothing, so the catch clause got the internal "no exception" marker and
/// the runner answered `memory-limit` for a script that handled the error. Measured on the unfixed runner:
/// every filler from 2.5 to 3.1 MB.
#[test]
fn a_refused_atom_table_growth_reaches_the_catch_clause_as_an_error() {
    assert_clean("assign, catch value", (2_600_000..=3_000_000).step_by(200_000), assign_catch_value);
}
