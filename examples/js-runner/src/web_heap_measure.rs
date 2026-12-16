//! Heap the JS runner's web globals cost (restactd#2198): what installing them adds to a realm, what the first read of each name
//! retains, and what a few large operations retain and peak at. A measurement, not a gate, so each test is `#[ignore]`d: run them with
//! `cargo test --manifest-path examples/js-runner/Cargo.toml web_heap -- --ignored --nocapture --test-threads=1`.
//! `RESTACT_JS_WEB_HEAP_REPORT=<file>` also writes the tables to a file.
//!
//! Every figure is bytes the script heap cap counts (the counting allocator's in-use total: each block rounded to 8, plus 8, plus
//! Rust's holds), read after a full GC unless it is a peak. A peak is found by moving a limit: the smallest headroom over the
//! heap just before the call (after a GC) with which the call still finishes, to 64 bytes, once under the cap and once under the
//! engine's own memory limit.
use super::heap::{CountingAlloc, Record};
use super::{
    install_globals, install_test_absorber, poll_tick, PollState, MAX_INTERRUPT_TICKS, POLL, SCRIPT_HEAP_BYTES,
    STACK_LIMIT_BYTES, TRIPPED, TRIP_FLAG,
};
use rquickjs::{CatchResultExt, Context, Runtime};
use std::cell::Cell;
use std::rc::Rc;

/// A runtime built as `new_runtime` builds one, with the allocator's counters kept so a test can read them.
struct Realm {
    rt: Runtime,
    ctx: Context,
    in_use: Rc<Cell<usize>>,
    cap: Rc<Cell<usize>>,
    record: Record,
}

impl Realm {
    fn new() -> Realm {
        let alloc = CountingAlloc::deferred();
        alloc.register();
        let (record, cap, in_use) = (alloc.record(), alloc.cap(), alloc.in_use());
        let rt = Runtime::new_with_alloc(alloc).unwrap();
        super::ENGINE.with(|e| e.set(std::ptr::null_mut()));
        TRIPPED.with(|t| t.set(false));
        cap.set(SCRIPT_HEAP_BYTES);
        rt.set_max_stack_size(STACK_LIMIT_BYTES);
        TRIP_FLAG.with(|f| *f.borrow_mut() = Some(Rc::new(Cell::new(false))));
        POLL.with(|p| p.set(PollState { ticks: 0, max: MAX_INTERRUPT_TICKS, after_trip: 0, after_overflow: 0 }));
        rt.set_interrupt_handler(Some(Box::new(poll_tick)));
        let ctx = Context::full(&rt).unwrap();
        Realm { rt, ctx, in_use, cap, record }
    }

    fn install(&self) {
        self.ctx.with(|c| install_globals(&c).unwrap());
    }

    fn eval(&self, src: &str) -> Result<(), String> {
        self.ctx.with(|c| c.eval::<(), _>(src).catch(&c).map_err(|e| e.to_string()))
    }

    /// The bytes the cap counts after a full collection. Blocks of 512 bytes or less come from engine arenas the cap does not see.
    fn held(&self) -> usize {
        self.rt.run_gc();
        self.in_use.get()
    }

    /// The engine's own total after a full collection: it counts the arena blocks too, but not what Rust holds on a script's behalf.
    fn engine(&self) -> usize {
        self.rt.run_gc();
        usize::try_from(self.rt.memory_usage().malloc_size).unwrap()
    }
}

/// The realm's retained heap at three points, and what the engine's own accounting says at each.
fn realm_figures() -> String {
    let mut md = String::from("| Point | Cap-counted bytes | Engine malloc_size | Blocks | Objects | Atoms |\n|---|---:|---:|---:|---:|---:|\n");
    let row = |md: &mut String, what: &str, r: &Realm| {
        let held = r.held();
        let m = r.rt.memory_usage();
        md.push_str(&format!(
            "| {what} | {held} | {} | {} | {} | {} |\n",
            m.malloc_size, m.malloc_count, m.obj_count, m.atom_count
        ));
    };
    let r = Realm::new();
    row(&mut md, "Context::full", &r);
    r.ctx.with(|c| install_test_absorber(&c).unwrap());
    row(
        &mut md,
        "after the test-only absorber globals alone (a test build adds these; the shipped runner does not)",
        &r,
    );
    let r = Realm::new();
    r.install();
    row(&mut md, "after install_globals (a test build, absorber included)", &r);
    md
}

#[test]
#[ignore = "a measurement: see the module comment"]
fn web_heap_realm() {
    let md = realm_figures();
    eprintln!("{md}");
    if let Ok(p) = std::env::var("RESTACT_JS_WEB_HEAP_REPORT") {
        std::fs::write(format!("{p}.realm"), md).unwrap();
    }
}

/// The smallest headroom over the heap before `call` (after `setup` and a full GC) with which the call finishes, under the
/// cap (what the script heap counts, Rust's holds included) and under the engine's own limit (every block, Rust's holds not).
fn peaks(setup: &str, call: &str) -> (usize, usize) {
    let fits = |extra: usize, engine: bool| -> bool {
        let r = Realm::new();
        r.install();
        r.eval(setup).unwrap();
        let (held, eng) = (r.held(), r.engine());
        if engine {
            r.rt.set_memory_limit(eng + extra);
        } else {
            r.cap.set(held + extra);
        }
        r.eval(call).is_ok() && r.record.get().is_none()
    };
    let find = |engine: bool| {
        let (mut lo, mut hi) = (0, SCRIPT_HEAP_BYTES);
        assert!(fits(hi, engine), "{call}: does not finish with the whole heap to spare");
        while hi - lo > 64 {
            let mid = (lo + hi) / 2;
            if fits(mid, engine) {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        hi
    };
    (find(false), find(true))
}

/// The heap held with the result kept, as the cap counts it and as the engine does, and what each still holds once the result is
/// dropped; each less the heap before the call.
fn retained(setup: &str, call: &str) -> (usize, usize, usize, usize) {
    let r = Realm::new();
    r.install();
    r.eval(setup).unwrap();
    // The first assignment adds the property; it is not the call's.
    r.eval("globalThis.__keep = undefined;").unwrap();
    let (base, eng) = (r.held(), r.engine());
    r.eval(&format!("globalThis.__keep = ({call});")).unwrap();
    let (kept, eng_kept) = (r.held(), r.engine());
    r.eval("globalThis.__keep = undefined;").unwrap();
    let (dropped, eng_dropped) = (r.held(), r.engine());
    (
        kept.saturating_sub(base),
        eng_kept.saturating_sub(eng),
        dropped.saturating_sub(base),
        eng_dropped.saturating_sub(eng),
    )
}

fn table(rows: &[(&str, &str, &str)]) -> String {
    let mut md = String::from(
        "| What | Retained, cap-counted | Retained, engine | Left after the result is dropped, cap | Left, engine | Peak above the heap before the call, cap | Peak, engine |\n|---|---:|---:|---:|---:|---:|---:|\n",
    );
    for (what, setup, call) in rows {
        let (kept, eng_kept, dropped, eng_dropped) = retained(setup, call);
        let (peak_cap, peak_eng) = peaks(setup, call);
        eprintln!("{what}: kept {kept}/{eng_kept}, dropped {dropped}/{eng_dropped}, peak {peak_cap}/{peak_eng}");
        md.push_str(&format!(
            "| {what} | {kept} | {eng_kept} | {dropped} | {eng_dropped} | {peak_cap} | {peak_eng} |\n"
        ));
    }
    md
}

const FIRST_USE: &[&str] = &[
    "TextEncoder",
    "TextDecoder",
    "crypto",
    "structuredClone",
    "URL",
    "URLSearchParams",
    "self",
    "navigator",
    "reportError",
];

#[test]
#[ignore = "a measurement: see the module comment"]
fn web_heap_first_use() {
    let calls: Vec<(String, String)> = FIRST_USE.iter().map(|n| ((*n).to_string(), format!("typeof {n}"))).collect();
    let all = FIRST_USE.iter().map(|n| format!("typeof {n}")).collect::<Vec<_>>().join(", ");
    let mut rows: Vec<(&str, &str, &str)> = calls.iter().map(|(n, c)| (n.as_str(), "", c.as_str())).collect();
    rows.push(("all nine in one call", "", all.as_str()));
    // Controls: a read of a name that is no lazy global, and an empty statement.
    rows.push(("control: typeof Math", "", "typeof Math"));
    rows.push(("control: void 0", "", "void 0"));
    let md = table(&rows);
    eprintln!("{md}");
    if let Ok(p) = std::env::var("RESTACT_JS_WEB_HEAP_REPORT") {
        std::fs::write(format!("{p}.first"), md).unwrap();
    }
}

#[test]
#[ignore = "a measurement: see the module comment"]
fn web_heap_ops() {
    // The class is built in the setup, so a row is the operation alone. The URL caps are MAX_INPUT and MAX_INPUT_BYTES (web/url.rs).
    let md = table(&[
        ("encode 1 MiB of narrow chars", "var e = new TextEncoder(), s = 'a'.repeat(1 << 20);", "e.encode(s)"),
        (
            "decode 1 MiB of ASCII bytes",
            "var d = new TextDecoder(), u = new Uint8Array(1 << 20).fill(97);",
            "d.decode(u)",
        ),
        (
            "structuredClone of an array of 100,000 integers",
            "structuredClone(1); var a = []; for (var k = 0; k < 100000; k++) a.push(k);",
            "structuredClone(a)",
        ),
        ("new URL of 16 Ki units", "new URL('http://a/'); var s = 'http://a/' + 'p'.repeat(16384 - 9);", "new URL(s)"),
        (
            "new URL of 32 Ki units (the cap), ASCII",
            "new URL('http://a/'); var s = 'http://a/' + 'p'.repeat(32768 - 9);",
            "new URL(s)",
        ),
        (
            "new URL of 12 Ki astral characters (the byte cap)",
            "new URL('http://a/'); var s = String.fromCodePoint(0x1f600).repeat(12288), b = 'http://a/';",
            "new URL(s, b)",
        ),
        (
            "new URLSearchParams of 40,000 pairs",
            "new URLSearchParams('a=1'); var s = 'b=1&a=2&'.repeat(20000);",
            "new URLSearchParams(s)",
        ),
    ]);
    eprintln!("{md}");
    if let Ok(p) = std::env::var("RESTACT_JS_WEB_HEAP_REPORT") {
        std::fs::write(format!("{p}.ops"), md).unwrap();
    }
}
