//! The generated builtin sweep: every native function reachable from script is called in a loop on a table of argument
//! shapes, and the largest fuel between two clock reads is reported per function. A function over the 10M bound that the
//! allow-list (js_runner_builtin_sweep.allow) does not name fails the run, and so does an entry whose function is now
//! under it, so the list cannot go stale (ADR-0182; restactd#2046).
//!
//! #[ignore]d: it runs thousands of instances. Run it with `make js-builtin-sweep`; it is required at every change to
//! the QuickJS patch series and at every QuickJS bump, beside the cost differential and the ASan run.
//!
//! One instance a cell: the JS prelude (js_runner_builtin_sweep/prelude.js) rebuilds the same function list in each, the
//! cell picks one by index, calls it inside `try` in a loop (so a throwing call measures the error path), and the clock
//! import of the harness ends the instance after 20 reads. Fuel is only the safety net: a function that never lets the
//! runner read the clock ends out of fuel, and the tail up to that point is its gap.
//!
//! Knobs: `RESTACT_SWEEP_JOBS` (threads, default min(cpus, 8)), `RESTACT_SWEEP_ONLY` (a substring of the function id;
//! skips the stale-entry check), `RESTACT_SWEEP_REPORT` (a file for the full table).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

mod js_runner_support;
use js_runner_support::{run, shared, Opts, Outcome, Run, Shared};

const PRELUDE: &str = include_str!("js_runner_builtin_sweep/prelude.js");
const ALLOW: &str = include_str!("js_runner_builtin_sweep.allow");

/// The bound a gap must stay under (ADR-0182 D3): the same figure the deadline cells assert.
const MAX_GAP_FUEL: u64 = 10_000_000;
/// Reads after the marker at which the harness clock ends the instance.
const READS: u64 = 20;
/// Safety-net fuel: the setup of the dearest cell (a 100k array, a 20k-key object) plus `READS` reads at the bound, with room.
const FUEL: u64 = 700_000_000;
/// Fuel a cell's setup may spend before the marker; more and the net is too small to prove a gap under the bound.
const MAX_SETUP_FUEL: u64 = FUEL - READS * MAX_GAP_FUEL - 100_000_000;
/// The least functions the prelude must find, so a broken walk fails loudly rather than sweeping nothing.
const MIN_FUNCTIONS: usize = 400;
/// Argument shapes every function is called on, then the long-input shapes.
const SHAPES: &[&str] = &["none", "n1", "d1", "s", "o", "a", "f", "f2", "ss", "nn", "od", "ta", "Ls", "La", "Lo", "Li"];
/// The shapes a function is called on with a receiver that grows with the input.
const LONG_RECEIVER_SHAPES: &[&str] = &["none", "n1", "d1", "s", "f", "ss", "nn"];

#[derive(Clone)]
struct Fun {
    id: String,
    ctor: bool,
    long_receiver: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Call,
    New,
}

struct Cell {
    fun: usize,
    mode: Mode,
    shape: &'static str,
    long_receiver: bool,
}

struct Reading {
    gap: u64,
    reads: usize,
    outcome: String,
    /// The instance stopped before it read the clock enough times to bound its gap.
    short: bool,
    setup_fuel: u64,
}

fn parse_list(json: &str) -> Vec<Fun> {
    // [["id",ctor,long],...]: ids hold no quote or backslash a plain split could trip on, checked below.
    let v: serde_json::Value = serde_json::from_str(json).expect("the prelude's list is JSON");
    v.as_array()
        .expect("an array")
        .iter()
        .map(|e| Fun {
            id: e[0].as_str().expect("an id").to_string(),
            ctor: e[1].as_i64() == Some(1),
            long_receiver: e[2].as_i64() == Some(1),
        })
        .collect()
}

fn enumerate(sh: &Shared) -> Vec<Fun> {
    let script = format!("{PRELUDE}\nfunction invoke(i) {{ return __S.list(); }}");
    let r = run(sh, &script, &Opts::default());
    let bytes = r.returned.unwrap_or_else(|| panic!("the prelude's enumeration did not return: {:?}", r.outcome));
    let text = String::from_utf8(bytes).unwrap();
    // The runner answers the returned string as JSON text of a JSON string.
    let inner: String = serde_json::from_str(&text).unwrap_or(text);
    parse_list(&inner)
}

fn cell_script(c: &Cell) -> String {
    let call = match c.mode {
        Mode::Call => "ra(f, R, A)",
        Mode::New => "rc(f, A)",
    };
    format!(
        "{PRELUDE}\nfunction invoke(i) {{ var e = __S.fns[{idx}]; var R = __S.receiver(e, {long}); var A = __S.shape('{shape}'); \
         var f = e.f, ra = __S.ra, rc = __S.rc; __S.log('hot'); for (;;) {{ try {{ {call}; }} catch (x) {{}} }} }}",
        idx = c.fun,
        long = c.long_receiver,
        shape = c.shape,
    )
}

fn measure(sh: &Shared, c: &Cell) -> Reading {
    let opts = Opts { fuel: FUEL, trap_after_marker: Some(READS), ..Opts::default() };
    let r: Run = run(sh, &cell_script(c), &opts);
    let outcome = match &r.outcome {
        Outcome::ClockTrap => "clock".to_string(),
        Outcome::OutOfFuel => "out-of-fuel".to_string(),
        Outcome::Backstop => "backstop".to_string(),
        Outcome::Returned(s) => format!("returned {}", s.chars().take(80).collect::<String>()),
        Outcome::Other(s) => format!("other {}", s.chars().take(80).collect::<String>()),
    };
    let Some(m) = r.marker else {
        return Reading { gap: 0, reads: 0, outcome: format!("no marker ({outcome})"), short: true, setup_fuel: r.fuel_used };
    };
    let marker_fuel = r.logs.iter().find(|(msg, _, _)| msg == "hot").map(|(_, f, _)| *f).unwrap_or(0);
    // The stretch from the marker to the first read mixes the setup's polling credit, so the gaps are between reads only
    // (the deadline cells exclude it too). A run that ends out of fuel adds its tail: the fuel left at its last read.
    let at = &r.reads[m..];
    let mut gap = at.windows(2).map(|w| w[0].saturating_sub(w[1])).max().unwrap_or(0);
    if matches!(r.outcome, Outcome::OutOfFuel) {
        gap = gap.max(at.last().copied().unwrap_or(marker_fuel));
    }
    let reads = r.reads.len() - m;
    let short = !matches!(r.outcome, Outcome::ClockTrap) && gap <= MAX_GAP_FUEL;
    Reading { gap, reads, outcome, short, setup_fuel: FUEL - marker_fuel }
}

struct Allow {
    family: String,
    issue: u64,
    reason: String,
}

fn parse_allow(text: &str) -> Vec<Allow> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("//"))
        .map(|l| {
            let mut it = l.splitn(3, char::is_whitespace);
            let family = it.next().unwrap().to_string();
            let issue = it
                .next()
                .and_then(|t| t.strip_prefix('#'))
                .and_then(|n| n.parse::<u64>().ok())
                .unwrap_or_else(|| panic!("allow-list entry {l:?}: the second field must be an open issue number like #1489"));
            let reason = it.next().unwrap_or("").trim().to_string();
            assert!(!reason.is_empty(), "allow-list entry {l:?}: a one-line reason is required");
            Allow { family, issue, reason }
        })
        .collect()
}

/// An entry names a function id exactly, or a prefix of ids with a trailing `*`.
fn names(entry: &str, id: &str) -> bool {
    match entry.strip_suffix('*') {
        Some(p) => id.starts_with(p),
        None => entry == id,
    }
}

#[test]
#[ignore = "a sweep of every builtin: make js-builtin-sweep"]
fn every_builtin_stays_under_the_gap_bound_or_is_allow_listed() {
    let Some(sh) = shared() else { return };
    let funs = enumerate(sh);
    let only = std::env::var("RESTACT_SWEEP_ONLY").ok().filter(|s| !s.is_empty());
    eprintln!("sweep: the prelude found {} functions", funs.len());
    assert!(
        funs.len() >= MIN_FUNCTIONS,
        "the prelude found only {} functions: the walk is broken ({:?})",
        funs.len(),
        funs.iter().map(|f| f.id.as_str()).collect::<Vec<_>>()
    );
    for must in ["String.prototype.slice", "Object.keys", "Map", "JSON.stringify", "Array.prototype.sort", "RegExp.prototype.exec"] {
        assert!(funs.iter().any(|f| f.id == must), "the prelude did not find {must}: the walk is broken");
    }

    let mut cells = Vec::new();
    for (i, f) in funs.iter().enumerate() {
        if only.as_deref().is_some_and(|o| !f.id.contains(o)) {
            continue;
        }
        for shape in SHAPES {
            cells.push(Cell { fun: i, mode: Mode::Call, shape, long_receiver: false });
            if f.ctor {
                cells.push(Cell { fun: i, mode: Mode::New, shape, long_receiver: false });
            }
        }
        if f.long_receiver {
            for shape in LONG_RECEIVER_SHAPES {
                cells.push(Cell { fun: i, mode: Mode::Call, shape, long_receiver: true });
            }
        }
    }
    assert!(!cells.is_empty(), "no function matches RESTACT_SWEEP_ONLY");

    let jobs = std::env::var("RESTACT_SWEEP_JOBS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get().min(8)));
    let next = AtomicUsize::new(0);
    let done: Mutex<Vec<(usize, Reading)>> = Mutex::new(Vec::new());
    let started = std::time::Instant::now();
    std::thread::scope(|s| {
        for _ in 0..jobs {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(c) = cells.get(i) else { break };
                let rd = measure(sh, c);
                done.lock().unwrap().push((i, rd));
            });
        }
    });
    let mut readings = done.into_inner().unwrap();
    readings.sort_by_key(|(i, _)| *i);
    eprintln!("sweep: {} cells over {} functions in {:.0?} on {jobs} threads", cells.len(), funs.len(), started.elapsed());

    let label = |c: &Cell| {
        format!("{}{}{}", if c.mode == Mode::New { "new " } else { "" }, c.shape, if c.long_receiver { "+long-receiver" } else { "" })
    };
    let mut table = String::new();
    // function id -> (worst gap, the cell that read it)
    let mut worst: BTreeMap<&str, (u64, String)> = BTreeMap::new();
    let mut unmeasured = Vec::new();
    let mut over_setup = Vec::new();
    let mut ended_early = 0usize;
    for (i, rd) in &readings {
        let c = &cells[*i];
        let id = funs[c.fun].id.as_str();
        table.push_str(&format!("SWEEP {id} [{}] gap {} reads {} setup {} {}\n", label(c), rd.gap, rd.reads, rd.setup_fuel, rd.outcome));
        if rd.setup_fuel > MAX_SETUP_FUEL {
            over_setup.push(format!("{id} [{}]: setup spent {} fuel", label(c), rd.setup_fuel));
        }
        if rd.short {
            ended_early += 1;
            unmeasured.push(format!("{id} [{}]: {} after {} reads", label(c), rd.outcome, rd.reads));
            continue;
        }
        let e = worst.entry(id).or_insert((0, String::new()));
        if rd.gap > e.0 {
            *e = (rd.gap, label(c));
        }
    }
    if let Ok(p) = std::env::var("RESTACT_SWEEP_REPORT") {
        std::fs::write(&p, &table).unwrap();
        eprintln!("sweep: full table in {p}");
    }
    eprintln!("sweep: {ended_early} cells ended before bounding their gap (an uncatchable stop or a trap); first 20:");
    for u in unmeasured.iter().take(20) {
        eprintln!("  {u}");
    }
    let mut ranked: Vec<(&str, &(u64, String))> = worst.iter().map(|(k, v)| (*k, v)).collect();
    ranked.sort_by_key(|a| std::cmp::Reverse(a.1 .0));
    eprintln!("sweep: the 40 widest functions:");
    for (id, (gap, cell)) in ranked.iter().take(40) {
        eprintln!("  {gap:>12}  {id}  [{cell}]");
    }
    let over: Vec<&(&str, &(u64, String))> = ranked.iter().filter(|(_, (g, _))| *g > MAX_GAP_FUEL).collect();
    // The shape that read widest, per function over the bound: one conversion (a long string to a number) shows as one shape.
    let mut by_shape: BTreeMap<&str, usize> = BTreeMap::new();
    for (_, (_, cell)) in &over {
        *by_shape.entry(cell.as_str()).or_default() += 1;
    }
    eprintln!("sweep: functions over the bound, by the widest cell: {by_shape:?}");
    eprintln!("sweep: {} families over {MAX_GAP_FUEL}:", over.len());
    for (id, (gap, cell)) in &over {
        eprintln!("  OVER {gap:>12}  {id}  [{cell}]");
    }

    assert!(over_setup.is_empty(), "cells whose setup left too small a net to prove a gap: {over_setup:#?}");
    // A sweep that measured little proves little: most cells must have reached the bound's reads.
    assert!(
        ended_early * 4 < readings.len(),
        "{ended_early} of {} cells ended before bounding their gap: the harness is not measuring",
        readings.len()
    );

    let allow = parse_allow(ALLOW);
    let mut problems = Vec::new();
    for (id, (gap, cell)) in &over {
        if !allow.iter().any(|a| names(&a.family, id)) {
            problems.push(format!("{id} reads {gap} fuel between clock reads [{cell}] and no allow-list entry names it"));
        }
    }
    if only.is_none() {
        for a in &allow {
            if !over.iter().any(|(id, _)| names(&a.family, id)) {
                problems.push(format!(
                    "allow-list entry {} (#{}: {}) names no function over {MAX_GAP_FUEL} now: delete it",
                    a.family, a.issue, a.reason
                ));
            }
        }
    }
    assert!(problems.is_empty(), "the builtin sweep:\n{}", problems.join("\n"));
}
