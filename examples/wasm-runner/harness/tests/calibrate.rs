//! Calibration of the wasm-runner pair (ADR-0162 D13): compile time and peak memory against size,
//! the per-function and adversarial shapes, the runner's peak for the 32 MiB case, the in-runner hash
//! cost and inner fuel per second. These are measurements, not checks, so every measurement is `#[ignore]`d
//! (the two guards at the end, which check the drivers still link the pair, are not):
//!
//! ```sh
//! CALIBRATION_RUN=run1 cargo test --release --manifest-path examples/wasm-runner/harness/Cargo.toml \
//!     --test calibrate -- --ignored --test-threads=1 --nocapture
//! ```
//!
//! Each test writes `calibration/runs/<CALIBRATION_RUN>/<item>.json`; `calibration/assemble.mjs` folds
//! two runs into `results.json`. Peaks are the largest total the outer store's limiter was asked to
//! grow the instance's linear memories to. Linear memory never shrinks and the instance is fresh, so
//! that is the instance's peak on this engine; the Node and workerd drivers measure it again. Times
//! are wall clock around instantiate and call on an outer engine with fuel and epochs off.
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use wasm_runner_harness::bindings::{rest_act::plugin, runner, PluginObjectComposeEventLlmHttpHandlerPre};
use wasm_runner_harness::calibration_shapes::{self as shapes, Bulk, Burn, Pair as Adapt};
use wasm_runner_harness::engine::{self, Env};
use wasm_runner_harness::frame::{self, Envelope, RunHeader};
use wasm_runner_harness::{artifact, fixtures, pool_shapes, validate_trap, Doubles};
use wasmtime::component::{Component, HasSelf, Linker, ResourceTable};
use wasmtime::{Engine, InstanceAllocationStrategy, ResourceLimiter, Store};
use wasmtime_wasi::{WasiCtx, WasiCtxView, WasiView};

const KIB: usize = 1024;
const MIB: usize = 1024 * 1024;
/// wasm32's own ceiling; an instance that wants more traps instead of being measured.
const CAP: usize = 4096 * MIB - 64 * KIB;
const SIZES: [(&str, usize); 5] = [("64 KiB", 64 * KIB), ("256 KiB", 256 * KIB), ("512 KiB", 512 * KIB), ("1 MiB", MIB), ("2 MiB", 2 * MIB)];

struct Peaks {
    total: usize,
    peak: usize,
    denied: bool,
    /// `total` and `peak` before the grow in flight, so a grow Wasmtime then refuses is not counted.
    before: (usize, usize),
}

impl ResourceLimiter for Peaks {
    fn memory_growing(&mut self, current: usize, desired: usize, _max: Option<usize>) -> wasmtime::Result<bool> {
        let total = self.total.saturating_sub(current).saturating_add(desired);
        if total > CAP {
            self.denied = true;
            return Ok(false);
        }
        self.before = (self.total, self.peak);
        self.total = total;
        self.peak = self.peak.max(total);
        Ok(true)
    }
    fn memory_grow_failed(&mut self, _error: wasmtime::Error) -> wasmtime::Result<()> {
        (self.total, self.peak) = self.before;
        Ok(())
    }
    fn table_growing(&mut self, _c: usize, _d: usize, _m: Option<usize>) -> wasmtime::Result<bool> {
        Ok(true)
    }
}

struct St {
    wasi: WasiCtx,
    table: ResourceTable,
    doubles: Doubles,
    peaks: Peaks,
}

impl WasiView for St {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView { ctx: &mut self.wasi, table: &mut self.table }
    }
}

fn linker(engine: &Engine) -> Linker<St> {
    let mut l = Linker::<St>::new(engine);
    wasmtime_wasi::p2::add_to_linker_sync(&mut l).expect("wasi");
    plugin::host::add_to_linker::<_, HasSelf<Doubles>>(&mut l, |s: &mut St| &mut s.doubles).expect("host");
    plugin::compose::add_to_linker::<_, HasSelf<Doubles>>(&mut l, |s: &mut St| &mut s.doubles).expect("compose");
    plugin::object::add_to_linker::<_, HasSelf<Doubles>>(&mut l, |s: &mut St| &mut s.doubles).expect("object");
    plugin::event::add_to_linker::<_, HasSelf<Doubles>>(&mut l, |s: &mut St| &mut s.doubles).expect("event");
    plugin::identity::add_to_linker::<_, HasSelf<Doubles>>(&mut l, |s: &mut St| &mut s.doubles).expect("identity");
    plugin::llm::add_to_linker::<_, HasSelf<Doubles>>(&mut l, |s: &mut St| &mut s.doubles).expect("llm");
    // The runtime build imports `fuel` where a verb imports `compose`, and the outer world is the HTTP
    // handler world, so the linker offers fuel, request and response too (as engine::linker does).
    runner::restactd::wasm_runner::fuel::add_to_linker::<_, HasSelf<Doubles>>(&mut l, |s: &mut St| &mut s.doubles).expect("fuel");
    plugin::request::add_to_linker::<_, HasSelf<Doubles>>(&mut l, |s: &mut St| &mut s.doubles).expect("request");
    plugin::response::add_to_linker::<_, HasSelf<Doubles>>(&mut l, |s: &mut St| &mut s.doubles).expect("response");
    l
}

/// The outer engine: restactd's proposal surface, no fuel or epoch checks (a JavaScript host has
/// neither), on-demand allocation, Wasmtime's default Cranelift level.
fn outer_engine() -> Engine {
    let mut c = engine::restactd_config();
    c.consume_fuel(false);
    c.epoch_interruption(false);
    c.allocation_strategy(InstanceAllocationStrategy::OnDemand);
    c.async_stack_size(32 * MIB);
    c.max_wasm_stack(16 * MIB);
    Engine::new(&c).expect("outer engine")
}

struct Rig {
    engine: Engine,
    compiler: Component,
    runner: Component,
    /// The compiler build with the pool-parity step removed, when `CALIBRATION_VARIANT_DIR` names it.
    no_pool_parity: Option<Component>,
}

fn load(engine: &Engine, path: &std::path::Path) -> Component {
    let bytes = std::fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    Component::new(engine, &bytes).unwrap_or_else(|e| panic!("{} does not compile: {e:#}", path.display()))
}

fn rig() -> &'static Rig {
    static RIG: OnceLock<Rig> = OnceLock::new();
    RIG.get_or_init(|| {
        let engine = outer_engine();
        let dir = pair_dir();
        let no_pool_parity = std::env::var_os("CALIBRATION_VARIANT_DIR").map(|d| load(&engine, &PathBuf::from(d).join(artifact::COMPILER_FILE)));
        Rig { compiler: load(&engine, &dir.join(artifact::COMPILER_FILE)), runner: load(&engine, &dir.join(artifact::RUNNER_FILE)), no_pool_parity, engine }
    })
}

struct Meas {
    result: Result<Vec<u8>, (String, String)>,
    peak: usize,
    denied: bool,
    wall: Duration,
    stderr: Vec<u8>,
    /// The fuel the frame handed back to the host (`fuel.settle`), when it settled.
    left: Option<u64>,
}

/// One frame into a fresh instance of `component`.
fn call(engine: &Engine, component: &Component, frame: &[u8]) -> Meas {
    let (engine, component, frame) = (engine.clone(), component.clone(), frame.to_vec());
    std::thread::Builder::new()
        .stack_size(64 * MIB)
        .spawn(move || {
            let l = linker(&engine);
            let capture = engine::Capture::new(validate_trap::CAPTURE_BYTES);
            let settled = Arc::new(AtomicU64::new(u64::MAX));
            let settle_into = settled.clone();
            let mut store = Store::new(
                &engine,
                St { wasi: engine::wasi_ctx_capturing(&Env::default(), Some(&capture)), table: ResourceTable::new(), doubles: Doubles::default().with_settle(move |n| settle_into.store(n, Ordering::Relaxed)), peaks: Peaks { total: 0, peak: 0, denied: false, before: (0, 0) } },
            );
            store.limiter(|s| &mut s.peaks);
            let pre = l.instantiate_pre(&component).and_then(PluginObjectComposeEventLlmHttpHandlerPre::new).expect("link");
            let t = Instant::now();
            let out = pre.instantiate(&mut store).and_then(|i| i.call_invoke(&mut store, &frame));
            let wall = t.elapsed();
            let result = match out {
                Ok(Ok(b)) => Ok(b),
                Ok(Err(e)) => Err((e.code, e.message)),
                Err(e) => Err(("trap".to_string(), format!("{e:#}").chars().take(200).collect())),
            };
            let left = Some(settled.load(Ordering::Relaxed)).filter(|n| *n != u64::MAX);
            Meas { result, peak: store.data().peaks.peak, denied: store.data().peaks.denied, wall, stderr: capture.contents(), left }
        })
        .expect("spawn")
        .join()
        .expect("the call thread panicked")
}

/// `call` repeated while it is quick (a second and third run), keeping every time and the first peak.
fn timed(engine: &Engine, component: &Component, frame: &[u8]) -> (Meas, Vec<f64>) {
    let first = call(engine, component, frame);
    let mut times = vec![ms(first.wall)];
    // CALIBRATION_REPEAT=n takes n samples of every point, however long it runs.
    let extra = repeat().map_or(if first.wall < Duration::from_secs(3) { 2 } else { 0 }, |n| n.saturating_sub(1));
    for _ in 0..extra {
        let again = call(engine, component, frame);
        assert_eq!(again.peak, first.peak, "a peak differs between identical calls");
        times.push(ms(again.wall));
    }
    (first, times)
}

fn repeat() -> Option<usize> {
    std::env::var("CALIBRATION_REPEAT").ok().and_then(|v| v.parse().ok())
}

/// False when CALIBRATION_POINTS (names joined by `|`) is set and omits `name`, so a re-run measures chosen points only.
fn wanted(name: &str) -> bool {
    std::env::var("CALIBRATION_POINTS").map_or(true, |p| p.split('|').any(|n| n == name))
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn min(v: &[f64]) -> f64 {
    v.iter().copied().fold(f64::INFINITY, f64::min)
}

fn load1() -> f64 {
    std::fs::read_to_string("/proc/loadavg").ok().and_then(|s| s.split(' ').next()?.parse().ok()).unwrap_or(-1.0)
}

fn pages(bytes: usize) -> usize {
    bytes.div_ceil(64 * KIB)
}

fn out_dir() -> PathBuf {
    let run = std::env::var("CALIBRATION_RUN").unwrap_or_else(|_| "scratch".into());
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../calibration/runs").join(run)
}

fn emit(item: &str, start_load: f64, body: Value) {
    let dir = out_dir();
    std::fs::create_dir_all(&dir).expect("runs dir");
    // The pair's hashes go with every item so assemble.mjs can refuse runs that measured different pairs.
    let doc = json!({ "item": item, "pair": pair_sha256(), "load1_start": start_load, "load1_end": load1(), "data": body });
    std::fs::write(dir.join(format!("{item}.json")), serde_json::to_string_pretty(&doc).expect("json")).expect("write");
    eprintln!("calibrate: {item} written (load {start_load} -> {})", load1());
}

/// A refusal the count makes before anything compiles.
fn refused_by_count(message: &str) -> bool {
    message.contains("functions, types and trampolines") || message.contains("nested component instances")
}

/// VALIDATE one component in a fresh compiler instance and describe the outcome.
fn validate_point(engine: &Engine, compiler: &Component, name: &str, shape: &str, param: Option<usize>, wasm: &[u8]) -> Value {
    wait_for_memory();
    let (units, instances) = shapes::units(wasm).map_or((Value::Null, Value::Null), |(u, i)| (json!(u), json!(i)));
    let (m, times) = timed(engine, compiler, &frame::validate_frame(wasm));
    let mut v = json!({
        "name": name, "shape": shape, "param": param, "bytes": wasm.len(), "functions": shapes::defined_functions(wasm),
        "units": units, "instances": instances, "peak_bytes": m.peak, "peak_pages": pages(m.peak), "peak_mib": m.peak as f64 / MIB as f64,
        "time_ms": min(&times), "times_ms": times, "outer_cap_hit": m.denied,
    });
    match m.result {
        Ok(b) => {
            let e = Envelope::parse(&b).expect("envelope");
            v["accepted"] = json!(true);
            v["artifact_bytes"] = json!(e.artifact.len());
            v["sha256"] = json!(hex(&e.sha256));
        }
        Err((code, message)) => record_refusal(&mut v, &code, &message, m.denied, &m.stderr),
    }
    eprintln!("  {name} @ {}: {}", wasm.len(), v);
    v
}

/// Writes a VALIDATE that returned no envelope into `v`. A trap short of the harness's own cap carries the answer a host gives
/// (ADR-0162 H14), read from the compiler's stderr and never from the trap text. Only a memory answer is the compiler's declared
/// maximum; any other trap is a crash and is not counted as that refusal.
fn record_refusal(v: &mut Value, code: &str, message: &str, denied: bool, stderr: &[u8]) {
    v["accepted"] = json!(false);
    if code == "trap" && !denied {
        let h14 = validate_trap::classify(stderr, false);
        v["compiled"] = json!(true);
        v[if h14.code == "invalid-component" { "refused_at_maximum" } else { "trapped" }] = json!(true);
        v["refusal"] = json!({ "code": h14.code, "message": h14.message });
    } else {
        v["compiled"] = json!(!refused_by_count(message));
        v["refusal"] = json!({ "code": code, "message": message.chars().take(160).collect::<String>() });
    }
}

#[cfg(test)]
mod record_refusal_tests {
    use super::*;

    fn record(code: &str, message: &str, denied: bool, stderr: &[u8]) -> Value {
        let mut v = json!({});
        record_refusal(&mut v, code, message, denied, stderr);
        v
    }

    #[test]
    fn a_trap_with_the_allocation_line_is_the_memory_refusal_at_the_maximum() {
        let v = record("trap", "error while executing at wasm backtrace: unreachable", false, b"memory allocation of 134217728 bytes failed\n");
        assert_eq!(v["accepted"], json!(false));
        assert_eq!(v["compiled"], json!(true));
        assert_eq!(v["refused_at_maximum"], json!(true));
        assert_eq!(v["refusal"], json!({ "code": "invalid-component", "message": validate_trap::MEMORY_TEXT }));
    }

    #[test]
    fn the_label_does_not_depend_on_the_trap_text() {
        let marked = b"capacity overflow\n";
        assert_eq!(record("trap", "unreachable", false, marked), record("trap", "wasm trap: something else entirely", false, marked));
        assert_eq!(record("trap", "memory allocation of 8 bytes failed", false, b""), record("trap", "unreachable", false, b""));
    }

    #[test]
    fn a_trap_with_no_memory_marker_is_a_crash_not_a_refusal_at_the_maximum() {
        for stderr in [&b""[..], b"thread 'main' panicked at x.rs:1:1:\nindex out of bounds\n"] {
            let v = record("trap", "unreachable", false, stderr);
            assert!(v.get("refused_at_maximum").is_none(), "{v}");
            assert_eq!(v["trapped"], json!(true));
            assert_eq!(v["compiled"], json!(true));
            assert_eq!(v["refusal"], json!({ "code": "internal", "message": validate_trap::CRASH_TEXT }));
        }
    }

    #[test]
    fn a_count_refusal_is_not_compiled_and_a_trap_always_is() {
        assert_eq!(record("invalid-component", "compiles 60000 functions, types and trampolines", false, b"")["compiled"], json!(false));
        assert_eq!(record("trap", "compiles 60000 functions, types and trampolines", false, b"")["compiled"], json!(true));
    }

    #[test]
    fn a_trap_at_the_harness_cap_and_a_compiler_refusal_keep_their_own_record() {
        let capped = record("trap", "unreachable", true, b"out of memory");
        assert!(capped.get("refused_at_maximum").is_none());
        assert_eq!(capped["refusal"]["code"], json!("trap"));
        let refused = record("invalid-component", "instance state over 1 MiB", false, b"out of memory");
        assert!(refused.get("refused_at_maximum").is_none());
        assert_eq!(refused["refusal"], json!({ "code": "invalid-component", "message": "instance state over 1 MiB" }));
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// `point` with restactd's native compile of `wasm` added when the compiler instance needed 100 MiB or more.
fn with_native(mut point: Value, wasm: &[u8]) -> Value {
    if point["compiled"] != json!(false) && point["peak_bytes"].as_u64().unwrap_or(0) >= 100 * MIB as u64 {
        let shape = point["shape"].as_str().unwrap_or("").to_string();
        point["native"] = native_compile(&shape, wasm);
    }
    point
}

/// `gen`'s output nearest `target`, or a note that the generator failed.
fn built(gen: &dyn Fn(usize) -> Vec<u8>, target: usize) -> Result<(Vec<u8>, usize), String> {
    catch_unwind(AssertUnwindSafe(|| shapes::scaled(gen, target))).map_err(|e| e.downcast_ref::<String>().cloned().or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default())
}

#[test]
#[ignore = "measurement"]
fn calibrate_validate_code_heavy() {
    let r = rig();
    let l0 = load1();
    let mut points = Vec::new();
    let mut sizes: Vec<(String, usize)> = SIZES.iter().map(|(n, s)| (n.to_string(), *s)).collect();
    sizes.extend([("4 MiB".into(), 4 * MIB), ("8 MiB".into(), 8 * MIB), ("10 MiB".into(), 10 * MIB - 100 * KIB)]);
    for (label, target) in sizes {
        let (wasm, n) = shapes::scaled(&shapes::code_heavy, target);
        points.push(validate_point(&r.engine, &r.compiler, &format!("code-heavy {label}"), "code_heavy", Some(n), &wasm));
    }
    for (name, rel) in [("js_runner", "examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm"), ("py_runner", "examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm")] {
        let wasm = std::fs::read(fixtures::repo_root().join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}; run scripts/build-{}-runner.sh", &name[..2]));
        points.push(validate_point(&r.engine, &r.compiler, name, "real", None, &wasm));
    }
    emit("validate_code_heavy", l0, json!(points));
}

/// Waits until 12 GB is available, so a heavy point does not push other sessions into swap.
fn wait_for_memory() {
    for _ in 0..720 {
        let avail_kib = std::fs::read_to_string("/proc/meminfo").ok().and_then(|s| s.lines().find(|l| l.starts_with("MemAvailable:")).and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())).unwrap_or(u64::MAX);
        if avail_kib > 12_000_000 {
            return;
        }
        std::thread::sleep(Duration::from_secs(5));
    }
}

/// Shapes whose native compile hit the 8 GiB cap: a larger size of the same shape is not run.
static CAPPED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// A native compile of `wasm` on the same Wasmtime with restactd's engine configuration (not the compile-child binary), in a fresh process so an earlier compile's heap cannot hide
/// this one's growth: the resident set's high-water mark above its level before the compile. The child
/// runs in a cgroup capped at 8 GiB with no swap; a child the cap kills is recorded as over the cap.
fn native_compile(shape: &str, wasm: &[u8]) -> Value {
    if CAPPED.lock().map(|c| c.iter().any(|s| s == shape)).unwrap_or(false) {
        return json!({ "ok": false, "skipped": "a smaller size of this shape already hit the 8 GiB cap", "size_bytes": wasm.len() });
    }
    let file = std::env::temp_dir().join(format!("calibrate-native-{}.wasm", std::process::id()));
    std::fs::write(&file, wasm).expect("write the component");
    // With CALIBRATION_REPEAT the child runs that many times and the quickest compile is kept.
    let mut best: Option<Value> = None;
    for _ in 0..repeat().unwrap_or(1) {
        let Some(v) = native_child(&file) else {
            if let Ok(mut c) = CAPPED.lock() {
                c.push(shape.to_string());
            }
            let _ = std::fs::remove_file(&file);
            return json!({ "ok": false, "peak": ">8 GiB (capped)", "size_bytes": wasm.len() });
        };
        if best.as_ref().is_none_or(|b| v["time_ms"].as_f64() < b["time_ms"].as_f64()) {
            best = Some(v);
        }
    }
    let _ = std::fs::remove_file(&file);
    best.unwrap_or_default()
}

/// One native compile of the component in `file`, in a memory-capped scope; `None` when the cap killed it.
fn native_child(file: &std::path::Path) -> Option<Value> {
    wait_for_memory();
    let out = std::process::Command::new("systemd-run")
        .args(["--user", "--scope", "-q", "-p", "MemoryMax=8G", "-p", "MemorySwapMax=0"])
        .arg(std::env::current_exe().expect("exe"))
        .args(["--ignored", "--exact", "calibrate_native_child", "--nocapture", "--test-threads=1"])
        .env("CALIBRATION_NATIVE_WASM", file)
        .output()
        .expect("run the native child");
    String::from_utf8_lossy(&out.stdout).lines().find_map(|l| l.split_once("NATIVE-RESULT ").and_then(|(_, j)| serde_json::from_str(j).ok()))
}

/// The child half of `native_compile`; does nothing unless the parent set the variable.
#[test]
#[ignore = "measurement helper"]
fn calibrate_native_child() {
    let Some(path) = std::env::var_os("CALIBRATION_NATIVE_WASM") else { return };
    let wasm = std::fs::read(path).expect("component");
    let mut c = engine::restactd_config();
    c.allocation_strategy(InstanceAllocationStrategy::OnDemand);
    let engine = Engine::new(&c).expect("native engine");
    let status = |key: &str| -> usize {
        std::fs::read_to_string("/proc/self/status").ok().and_then(|s| s.lines().find(|l| l.starts_with(key)).and_then(|l| l.split_whitespace().nth(1)?.parse::<usize>().ok())).unwrap_or(0) * KIB
    };
    // Writing 5 resets the high-water mark to the current resident set.
    let reset = std::fs::write("/proc/self/clear_refs", "5").is_ok();
    let before = status("VmRSS:");
    let t = Instant::now();
    let out = engine.precompile_component(&wasm);
    let wall = t.elapsed();
    let hwm = status("VmHWM:");
    let v = json!({ "ok": out.is_ok(), "reset_hwm": reset, "rss_growth_bytes": hwm.saturating_sub(before), "time_ms": ms(wall), "artifact_bytes": out.map(|a| a.len()).unwrap_or(0) });
    println!("NATIVE-RESULT {v}");
}

#[test]
#[ignore = "measurement"]
fn calibrate_per_function() {
    let r = rig();
    let l0 = load1();
    // The largest count restactd's compiled-unit count accepts, for each shape.
    let largest = |gen: &dyn Fn(usize) -> Vec<u8>| -> usize {
        let ok = |n: usize| shapes::units(&gen(n)).is_some_and(|(u, _)| u <= 50_000);
        let (mut lo, mut hi) = (1usize, 70_000usize);
        while lo + 1 < hi {
            let mid = (lo + hi) / 2;
            if ok(mid) { lo = mid } else { hi = mid }
        }
        lo
    };
    let mut points = Vec::new();
    for (shape, gen) in [("empty_funcs", &shapes::empty_funcs as &dyn Fn(usize) -> Vec<u8>), ("empty_funcs_escaped", &shapes::empty_funcs_escaped)] {
        let top = largest(gen);
        // Nothing here is instantiated, so only the core module's own instance state counts: the points between 32,753 and
        // the count ceiling bracket where the pool check refuses it. `run_many_functions` has the instantiated shape's edge.
        let mut counts = vec![0usize, 4096, 16_384, 32_752, 32_753, 36_000, 40_000, 44_000, 65_536, top, top + 1];
        counts.sort_unstable();
        counts.dedup();
        for n in counts {
            let wasm = gen(n);
            let mut p = validate_point(&r.engine, &r.compiler, &format!("{shape} x{n}"), shape, Some(n), &wasm);
            p["largest_accepted_count"] = json!(top);
            if p["compiled"] != json!(false) && n >= 4096 {
                p["native"] = native_compile(shape, &wasm);
            }
            points.push(p);
        }
    }
    emit("per_function", l0, json!(points));
}

type Gen = Box<dyn Fn(usize) -> Vec<u8>>;

/// The generators whose size is a byte target, by shape name.
fn byte_shapes() -> Vec<(&'static str, Gen)> {
    let adapt = |k: Adapt| move |n: usize| shapes::adapters(n, k);
    vec![
        ("live_values", Box::new(shapes::live_values)),
        ("many_locals", Box::new(shapes::many_locals)),
        ("nested_globals", Box::new(shapes::nested_globals)),
        ("import_list", Box::new(shapes::import_list)),
        ("memories_many_modules", Box::new(shapes::memories_many_modules)),
        ("adapters_utf16_to_utf8", Box::new(adapt(Adapt::Utf16ToUtf8))),
        ("adapters_latin1_wide", Box::new(adapt(Adapt::Latin1ToUtf8Wide))),
        ("adapters_opaque_alias", Box::new(adapt(Adapt::OpaqueAlias))),
        ("nested_br_table", Box::new(shapes::nested_br_table)),
        ("memories_one_module", Box::new(shapes::memories_one_module)),
        ("table_filled", Box::new(shapes::table_filled)),
    ]
}

/// Labels of the sizes a byte shape is measured at; the four small ones only for the probes.
fn size_targets(shape: &str) -> Vec<(&'static str, usize)> {
    let small = [("4 KiB", 4 * KIB), ("8 KiB", 8 * KIB), ("16 KiB", 16 * KIB), ("32 KiB", 32 * KIB)];
    let probe = matches!(shape, "nested_br_table" | "live_values");
    small.into_iter().filter(|_| probe).chain(SIZES).collect()
}

#[test]
#[ignore = "measurement"]
fn calibrate_adversarial_shapes() {
    let r = rig();
    let l0 = load1();
    let byte_shapes = byte_shapes();
    let only = std::env::var("CALIBRATION_SHAPES").ok();
    let mut points = Vec::new();
    for (shape, gen) in &byte_shapes {
        if only.as_deref().is_some_and(|o| !o.split(',').any(|s| s == *shape)) {
            continue;
        }
        // Below the brief's smallest size, so a size cap that fits a small budget can be read off.
        for (label, target) in size_targets(shape).into_iter().filter(|(l, _)| wanted(&format!("{shape} {l}"))) {
            match built(gen.as_ref(), target) {
                Ok((wasm, n)) => points.push(with_native(validate_point(&r.engine, &r.compiler, &format!("{shape} {label}"), shape, Some(n), &wasm), &wasm)),
                Err(e) => points.push(json!({ "name": format!("{shape} {label}"), "shape": shape, "generator_failed": e })),
            }
        }
    }
    let fixed: Vec<(String, &str, usize, Vec<u8>)> = [4usize, 6, 8, 10, 11]
        .iter()
        .map(|d| (format!("instance_tree depth {d}"), "instance_tree", *d, shapes::instance_tree(*d)))
        .chain([1usize, 10, 100].iter().map(|n| (format!("tables_hostile x{n}"), "tables_hostile", *n, shapes::tables_hostile(*n))))
        .chain([2_000usize, 5_000, 10_000, 15_000, 20_000, 25_000].iter().map(|d| (format!("nested_br_table_one depth {d}"), "nested_br_table_one", *d, shapes::nested_br_table_one(*d))))
        .collect();
    for (name, shape, n, wasm) in fixed.into_iter().filter(|f| wanted(&f.0)) {
        if only.as_deref().is_some_and(|o| !o.split(',').any(|s| s == shape)) {
            continue;
        }
        points.push(with_native(validate_point(&r.engine, &r.compiler, &name, shape, Some(n), &wasm), &wasm));
    }
    emit("adversarial_shapes", l0, json!(points));
}

#[test]
#[ignore = "measurement"]
fn calibrate_pool_parity_shapes() {
    let r = rig();
    let l0 = load1();
    let vector: Value = serde_json::from_str(&std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../tests/pool-parity.json")).expect("vector")).expect("json");
    let mut points = Vec::new();
    for e in vector["entries"].as_array().expect("entries") {
        let name = e["name"].as_str().expect("name");
        let wasm = pool_shapes::build(e);
        let mut p = validate_point(&r.engine, &r.compiler, name, e["shape"].as_str().expect("shape"), None, &wasm);
        p["expected_runner"] = e["runner"].clone();
        p["entry"] = e.clone();
        // The RUN peak at an accepted boundary: the allocations outside the instance's VMContext, times the instances.
        if p["accepted"] == json!(true) {
            let env = r.compiler_validate(&wasm).expect("an accepted entry validates");
            let header = RunHeader { expected_sha256: env.sha256, ..RunHeader::new(&env.artifact, fixtures::FUEL, fixtures::MEMORY) };
            let (m, times) = timed(&r.engine, &r.runner, &frame::run_frame(&header, &env.artifact, b""));
            p["run"] = json!({ "ok": m.result.is_ok(), "error": m.result.as_ref().err().map(|e| format!("{}: {}", e.0, e.1.chars().take(120).collect::<String>())),
                "peak_bytes": m.peak, "peak_pages": pages(m.peak), "peak_mib": m.peak as f64 / MIB as f64, "time_ms": min(&times), "times_ms": times });
        }
        points.push(p);
    }
    emit("pool_parity_shapes", l0, json!(points));
}

#[test]
#[ignore = "measurement"]
fn calibrate_run_many_functions() {
    let r = rig();
    let l0 = load1();
    let mut points = Vec::new();
    // 32,751 is the most escaped functions one instantiated module may have (`tests/pool-parity.json`); 32,752 is refused.
    let cases: Vec<(String, Vec<u8>)> = [4096usize, 16_384, 32_751, 32_752, 49_000]
        .iter()
        .flat_map(|n| {
            vec![
                (format!("empty_funcs x{n}, not instantiated"), shapes::empty_funcs(*n)),
                (format!("escaped x{n}, not instantiated"), shapes::empty_funcs_escaped(*n)),
                (format!("escaped x{n}, instantiated once"), pool_shapes::escaped_funcs(*n, 1)),
            ]
        })
        .collect();
    for (name, wasm) in cases.into_iter().filter(|c| wanted(&c.0)) {
        let (units, _) = shapes::units(&wasm).unwrap_or((0, 0));
        let v = r.compiler_validate(&wasm);
        let Some(env) = v else {
            points.push(json!({ "name": name, "bytes": wasm.len(), "units": units, "accepted": false }));
            continue;
        };
        let header = RunHeader { expected_sha256: env.sha256, ..RunHeader::new(&env.artifact, fixtures::FUEL, fixtures::MEMORY) };
        let (m, times) = timed(&r.engine, &r.runner, &frame::run_frame(&header, &env.artifact, b""));
        points.push(json!({ "name": name, "bytes": wasm.len(), "units": units, "functions": shapes::defined_functions(&wasm), "accepted": true,
            "artifact_bytes": env.artifact.len(), "run_ok": m.result.is_ok(), "run_error": m.result.as_ref().err().map(|e| format!("{}: {}", e.0, e.1.chars().take(120).collect::<String>())),
            "run_peak_bytes": m.peak, "run_peak_pages": pages(m.peak), "run_peak_mib": m.peak as f64 / MIB as f64, "run_time_ms": min(&times) }));
        eprintln!("  {}", points.last().expect("point"));
    }
    emit("run_many_functions", l0, json!(points));
}

impl Rig {
    /// VALIDATE's envelope, or `None` when it refuses.
    fn compiler_validate(&self, wasm: &[u8]) -> Option<Envelope> {
        call(&self.engine, &self.compiler, &frame::validate_frame(wasm)).result.ok().map(|b| Envelope::parse(&b).expect("envelope"))
    }
}

#[test]
#[ignore = "measurement"]
fn calibrate_translation_cost() {
    let r = rig();
    let l0 = load1();
    let mut points = Vec::new();
    for (name, rel) in [("js_runner", "examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm"), ("py_runner", "examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm")] {
        let wasm = std::fs::read(fixtures::repo_root().join(rel)).expect("runner wasm");
        let with = validate_point(&r.engine, &r.compiler, name, "real", None, &wasm);
        let without = r.no_pool_parity.as_ref().map(|c| validate_point(&r.engine, c, name, "real, no pool-parity step", None, &wasm));
        points.push(json!({ "name": name, "with_pool_parity": with, "without_pool_parity": without }));
    }
    // Describe the variant rather than record its local path, which would leak a checkout path into results.json.
    let variant = r.no_pool_parity.as_ref().map(|_| "a compiler build with the pool-parity step removed");
    emit("translation_cost", l0, json!({ "variant_dir": variant, "points": points }));
}

#[test]
#[ignore = "measurement"]
fn calibrate_hash_cost() {
    let r = rig();
    let l0 = load1();
    let mut points = Vec::new();
    for mib in [1usize, 4, 8, 16] {
        let art = shapes::noise(mib * MIB);
        let good = RunHeader::new(&art, fixtures::FUEL, fixtures::MEMORY);
        // Arm 1 hashes the artifact and stops on the mismatch; arm 2 stops on the version, before hashing.
        let hashed = frame::run_frame(&RunHeader { expected_sha256: [0xee; 32], ..good.clone() }, &art, b"");
        let skipped = frame::run_frame(&RunHeader { version: 9, ..good }, &art, b"");
        let (mut a, mut b, mut ca, mut cb, mut pa, mut pb) = (Vec::new(), Vec::new(), String::new(), String::new(), 0, 0);
        for _ in 0..9 {
            let m = call(&r.engine, &r.runner, &hashed);
            a.push(ms(m.wall));
            (ca, pa) = (m.result.err().map(|e| format!("{}: {}", e.0, e.1.chars().take(80).collect::<String>())).unwrap_or_default(), m.peak);
            let m = call(&r.engine, &r.runner, &skipped);
            b.push(ms(m.wall));
            (cb, pb) = (m.result.err().map(|e| format!("{}: {}", e.0, e.1.chars().take(80).collect::<String>())).unwrap_or_default(), m.peak);
        }
        let (ma, mb) = (min(&a), min(&b));
        points.push(json!({ "artifact_mib": mib, "hash_arm_ms": ma, "skip_arm_ms": mb, "hash_arm_all_ms": a, "skip_arm_all_ms": b,
            "hash_ms": ma - mb, "hash_ms_per_mib": (ma - mb) / mib as f64, "hash_arm_answer": ca, "skip_arm_answer": cb, "hash_arm_peak_bytes": pa, "skip_arm_peak_bytes": pb }));
        eprintln!("  {mib} MiB: {}", points.last().expect("point"));
    }
    emit("hash_cost", l0, json!(points));
}

#[test]
#[ignore = "measurement"]
fn calibrate_d13_run() {
    let r = rig();
    let l0 = load1();
    let mut points = Vec::new();
    // A 1 MiB component: the echo verb around code-heavy filler.
    let (echo, n) = shapes::scaled(&|n| shapes::echo_verb(n, None), MIB);
    let (worst, _) = shapes::scaled(&|n| shapes::echo_verb(n, Some(512)), MIB);
    // The doubling worst case for the default 512 MiB cap, as the runner's own memory tests drive it.
    let worst512 = fixtures::grow_by_size_plus_one();
    let cases: Vec<(&str, Vec<u8>, usize, usize)> = vec![
        ("D13: echo, 32 MiB cap, 12 MiB input", echo.clone(), 32 * MIB, 12 * MIB),
        ("echo, 32 MiB cap, no input", echo.clone(), 32 * MIB, 0),
        ("worst growth to the 32 MiB cap, 12 MiB input", worst, 32 * MIB, 12 * MIB),
        ("echo, 512 MiB cap, 12 MiB input", echo, 512 * MIB, 12 * MIB),
        ("worst growth to the 512 MiB cap (D12), no input", worst512, 512 * MIB, 0),
    ];
    for (name, wasm, cap, input) in cases.into_iter().filter(|c| wanted(c.0)) {
        let env = r.compiler_validate(&wasm).unwrap_or_else(|| panic!("{name}: VALIDATE refused the verb"));
        let header = RunHeader { expected_sha256: env.sha256, ..RunHeader::new(&env.artifact, fixtures::FUEL, cap as u64) };
        let data = shapes::noise(input);
        let (m, times) = timed(&r.engine, &r.runner, &frame::run_frame(&header, &env.artifact, &data));
        let echoed = m.result.as_ref().map(|b| b == &data).unwrap_or(false);
        points.push(json!({ "name": name, "component_bytes": wasm.len(), "filler_functions": n, "artifact_bytes": env.artifact.len(), "inner_cap_bytes": cap, "input_bytes": input,
            "ok": m.result.is_ok(), "echoed_input": echoed, "answer_bytes": m.result.as_ref().map(Vec::len).ok(),
            "error": m.result.as_ref().err().map(|e| format!("{}: {}", e.0, e.1.chars().take(120).collect::<String>())),
            "peak_bytes": m.peak, "peak_pages": pages(m.peak), "peak_mib": m.peak as f64 / MIB as f64, "time_ms": min(&times), "times_ms": times }));
        eprintln!("  {}", points.last().expect("point"));
    }
    emit("d13_run", l0, json!(points));
}

#[test]
#[ignore = "measurement"]
fn calibrate_inner_fuel_per_second() {
    let r = rig();
    let l0 = load1();
    let mut points = Vec::new();
    for (name, kind) in [("spin (br to itself)", Burn::Spin), ("mixed (arithmetic, load, store)", Burn::Mixed)] {
        let env = r.compiler_validate(&shapes::burner(kind)).expect("burner validates");
        let mut runs = Vec::new();
        for fuel in [200_000_000u64, 1_200_000_000] {
            let header = RunHeader { expected_sha256: env.sha256, ..RunHeader::new(&env.artifact, fuel, fixtures::MEMORY) };
            let frame = frame::run_frame(&header, &env.artifact, b"");
            let times: Vec<f64> = (0..3).map(|_| ms(call(&r.engine, &r.runner, &frame).wall)).collect();
            let m = call(&r.engine, &r.runner, &frame);
            runs.push(json!({ "fuel": fuel, "time_ms": min(&times), "times_ms": times, "answer": m.result.err().map(|e| e.0) }));
        }
        let (f1, f2) = (runs[0]["fuel"].as_f64().expect("f"), runs[1]["fuel"].as_f64().expect("f"));
        let (t1, t2) = (runs[0]["time_ms"].as_f64().expect("t"), runs[1]["time_ms"].as_f64().expect("t"));
        points.push(json!({ "verb": name, "runs": runs, "fuel_per_second_slope": (f2 - f1) / ((t2 - t1) / 1000.0), "fuel_per_second_large_run": f2 / (t2 / 1000.0) }));
        eprintln!("  {}", points.last().expect("point"));
    }
    emit("inner_fuel_per_second", l0, json!(points));
}

/// `limits.max_inner_memory` of wasm-runner.json: the cap the bulk fixtures are sized to.
fn inner_memory_cap() -> u64 {
    let path = fixtures::repo_root().join("examples/wasm-runner/wasm-runner.json");
    let json: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))).expect("wasm-runner.json");
    json["limits"]["max_inner_memory"].as_u64().expect("limits.max_inner_memory")
}

/// Wasmtime checks no fuel while one bulk operation runs, so each of these is one stretch of work the host cannot
/// stop: a 512 MiB fill, copy and grow, and the instantiation of a 512 MiB memory. `CALIBRATION_POINTS=fill_512mib|...`
/// picks some. The time is the whole frame (an instantiation of the 512 MiB memory is in every one but the grow's);
/// the fuel is what the frame settled, so what the operation was charged afterwards.
#[test]
#[ignore = "measurement"]
fn calibrate_bulk() {
    let r = rig();
    let cap = inner_memory_cap();
    assert_eq!(cap, 512 * MIB as u64, "the bulk items are named for a 512 MiB inner cap");
    let l0 = load1();
    let mut points = Vec::new();
    for (name, op) in [("fill_512mib", Bulk::Fill), ("copy_512mib", Bulk::Copy), ("grow_to_512mib", Bulk::Grow), ("instantiate_512mib", Bulk::Instantiate)].into_iter().filter(|c| wanted(c.0)) {
        let env = r.compiler_validate(&shapes::bulk(op)).unwrap_or_else(|| panic!("{name}: VALIDATE refused the fixture"));
        let header = RunHeader { expected_sha256: env.sha256, ..RunHeader::new(&env.artifact, fixtures::FUEL, cap) };
        let frame = frame::run_frame(&header, &env.artifact, b"");
        let mut times = Vec::new();
        let mut charged = None;
        for _ in 0..repeat().unwrap_or(5) {
            let m = call(&r.engine, &r.runner, &frame);
            if let Err((code, message)) = &m.result {
                panic!("{name}: the fixture did not return: {code}: {message}");
            }
            let used = fixtures::FUEL - m.left.unwrap_or_else(|| panic!("{name}: the frame never settled"));
            assert_eq!(*charged.get_or_insert(used), used, "{name}: the fuel charged differs between identical calls");
            times.push(ms(m.wall));
        }
        points.push(json!({ "name": name, "time_ms": min(&times), "times_ms": times, "fuel_charged": charged }));
        eprintln!("  {}", points.last().expect("point"));
    }
    emit("bulk_ops", l0, json!(points));
}

#[test]
#[ignore = "measurement"]
fn calibrate_baselines() {
    let r = rig();
    let l0 = load1();
    let tiny = fixtures::verb_component("");
    let v = validate_point(&r.engine, &r.compiler, "trivial verb", "baseline", None, &tiny);
    let env = r.compiler_validate(&tiny).expect("trivial validates");
    let header = RunHeader { expected_sha256: env.sha256, ..RunHeader::new(&env.artifact, fixtures::FUEL, fixtures::MEMORY) };
    let (m, times) = timed(&r.engine, &r.runner, &frame::run_frame(&header, &env.artifact, b""));
    emit("baselines", l0, json!({ "validate_trivial": v, "run_trivial": { "peak_bytes": m.peak, "peak_pages": pages(m.peak), "time_ms": min(&times), "times_ms": times, "artifact_bytes": env.artifact.len() } }));
}

/// The pair every calibration test measures: `WASM_RUNNER_PAIR_DIR` (a release build's output), else the local build.
fn pair_dir() -> PathBuf {
    match std::env::var_os("WASM_RUNNER_PAIR_DIR") {
        // Cargo runs a test from the package directory; a relative path is the repository's.
        Some(d) if !d.is_empty() => fixtures::repo_root().join(d),
        _ => artifact::dir(),
    }
}

fn pair_sha256() -> Value {
    let read = |f: &str| std::fs::read(pair_dir().join(f)).unwrap_or_else(|e| panic!("{f}: {e}"));
    json!({ "compiler": sha256_hex(&read(artifact::COMPILER_FILE)), "runner": sha256_hex(&read(artifact::RUNNER_FILE)) })
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex(&Sha256::digest(bytes))
}

/// Re-measures a fixed set on one pair, in about two minutes, and writes
/// `calibration/runs/anchors-<CALIBRATION_ANCHOR_LABEL>.json`. `WASM_RUNNER_PAIR_DIR` picks the pair
/// (a relative path is the repository's); the label defaults to `local`. `calibration/assemble.mjs`
/// compares the file with the full calibration's values and is the only writer of `results.json`.
#[test]
#[ignore = "measurement"]
fn calibrate_anchors() {
    let dir = pair_dir();
    let engine = outer_engine();
    let comp_bytes = std::fs::read(dir.join(artifact::COMPILER_FILE)).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
    let run_bytes = std::fs::read(dir.join(artifact::RUNNER_FILE)).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
    let (compiler, runner) = (Component::new(&engine, &comp_bytes).expect("compiler"), Component::new(&engine, &run_bytes).expect("runner"));
    let l0 = load1();
    let samples = |component: &Component, frame: &[u8]| -> (Meas, f64) {
        let first = call(&engine, component, frame);
        let mut t = vec![ms(first.wall)];
        for _ in 0..2 {
            let again = call(&engine, component, frame);
            assert_eq!(again.peak, first.peak, "a peak differs between identical calls");
            t.push(ms(again.wall));
        }
        (first, min(&t))
    };
    let read = |rel: &str| std::fs::read(fixtures::repo_root().join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"));
    let mut points: Vec<(String, usize, f64)> = Vec::new();
    let mut validate = |name: &str, wasm: &[u8], accepted: bool| {
        wait_for_memory();
        let (m, t) = samples(&compiler, &frame::validate_frame(wasm));
        assert_eq!(m.result.is_ok(), accepted, "{name}: VALIDATE {}", if accepted { "refused" } else { "was expected to trap at the declared maximum" });
        assert!(accepted || (!m.denied && pages(m.peak) <= 1024 * MIB / (64 * KIB)), "{name}: the peak is past the declared maximum");
        if !accepted {
            let a = validate_trap::classify(&m.stderr, false);
            assert_eq!((a.code.as_str(), a.message.as_str()), ("invalid-component", validate_trap::MEMORY_TEXT), "{name}: the trap is not the memory refusal: {:?}", m.result);
        }
        points.push((format!("VALIDATE {name}"), m.peak, t));
    };
    validate("trivial verb", &fixtures::verb_component(""), true);
    validate("code-heavy 10 MiB", &shapes::scaled(&shapes::code_heavy, 10 * MIB - 100 * KIB).0, true);
    validate("nested_br_table_one depth 10000", &shapes::nested_br_table_one(10_000), true);
    // Past the compiler's declared 1024 MiB maximum: the allocation fails and the instance traps with a memory marker; the peak is the last growth that succeeded, at or below the maximum.
    validate("nested_br_table_one depth 15000", &shapes::nested_br_table_one(15_000), false);
    validate("js_runner", &read("examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm"), true);
    validate("py_runner", &read("examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm"), true);
    // The echo verb under a 32 MiB inner cap with a 12 MiB input (the D13 case).
    let (echo, _) = shapes::scaled(&|n| shapes::echo_verb(n, None), MIB);
    let env = Envelope::parse(&call(&engine, &compiler, &frame::validate_frame(&echo)).result.expect("echo validates")).expect("envelope");
    let header = RunHeader { expected_sha256: env.sha256, ..RunHeader::new(&env.artifact, fixtures::FUEL, (32 * MIB) as u64) };
    let (m, t) = samples(&runner, &frame::run_frame(&header, &env.artifact, &shapes::noise(12 * MIB)));
    assert!(m.result.is_ok(), "the D13 case must complete");
    points.push(("RUN D13: echo, 32 MiB cap, 12 MiB input".into(), m.peak, t));

    let rows: Vec<Value> = points.iter().map(|(name, peak, t)| json!({ "name": name, "peak_bytes": peak, "peak_pages": pages(*peak), "time_ms": t })).collect();
    let label = std::env::var("CALIBRATION_ANCHOR_LABEL").unwrap_or_else(|_| "local".into());
    // The pair is named by its path under the repository, never an absolute one; `assemble.mjs` joins this file into results.json.
    let canon = |p: &std::path::Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let pair = canon(&dir).strip_prefix(canon(&fixtures::repo_root())).map_or_else(|_| "outside the repository".to_string(), |r| r.display().to_string());
    let doc = json!({ "label": label, "pair": pair, "compiler_sha256": sha256_hex(&comp_bytes), "runner_sha256": sha256_hex(&run_bytes), "load1_start": l0, "load1_end": load1(), "points": rows });
    let runs = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../calibration/runs");
    std::fs::create_dir_all(&runs).expect("runs dir");
    std::fs::write(runs.join(format!("anchors-{label}.json")), serde_json::to_string_pretty(&doc).expect("json") + "\n").expect("write the anchors file");
    for r in &rows {
        eprintln!("  {r}");
    }
}

/// The bulk fixtures, which are not VALIDATE points, so they stay out of the manifest the Node and workerd drivers walk.
fn write_bulk_inputs(dir: &std::path::Path) {
    std::fs::create_dir_all(dir).expect("inputs dir");
    for (file, op) in [("bulk-fill.wasm", Bulk::Fill), ("bulk-copy.wasm", Bulk::Copy), ("bulk-grow.wasm", Bulk::Grow), ("bulk-instantiate.wasm", Bulk::Instantiate)] {
        std::fs::write(dir.join(file), shapes::bulk(op)).expect("write bulk input");
    }
}

/// Writes only the bulk fixtures into `calibration/node/inputs/`, for a bulk-only run that needs neither the runners' builds nor the rest.
#[test]
#[ignore = "measurement input"]
fn calibrate_export_bulk_inputs() {
    write_bulk_inputs(&PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../calibration/node/inputs"));
}

/// Writes the components the Node driver compiles and runs into `calibration/node/inputs/`, so both
/// engines see byte-identical inputs.
#[test]
#[ignore = "measurement input"]
fn calibrate_export_inputs() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../calibration/node/inputs");
    std::fs::create_dir_all(&dir).expect("inputs dir");
    let mut manifest = Vec::new();
    let mut put = |file: &str, name: &str, wasm: &[u8]| {
        std::fs::write(dir.join(file), wasm).expect("write input");
        manifest.push(json!({ "file": file, "name": name, "bytes": wasm.len(), "functions": shapes::defined_functions(wasm) }));
    };
    for (label, target) in [("64 KiB", 64 * KIB), ("256 KiB", 256 * KIB), ("512 KiB", 512 * KIB), ("1 MiB", MIB), ("2 MiB", 2 * MIB), ("4 MiB", 4 * MIB), ("8 MiB", 8 * MIB), ("10 MiB", 10 * MIB - 100 * KIB)] {
        let (wasm, _) = shapes::scaled(&shapes::code_heavy, target);
        put(&format!("code-heavy-{}.wasm", label.replace(' ', "")), &format!("code-heavy {label}"), &wasm);
    }
    for (name, rel) in [("js_runner", "examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm"), ("py_runner", "examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm")] {
        put(&format!("{name}.wasm"), name, &std::fs::read(fixtures::repo_root().join(rel)).expect("runner wasm"));
    }
    for n in [4096usize, 16_384, 49_992] {
        put(&format!("empty-funcs-{n}.wasm"), &format!("empty_funcs x{n}"), &shapes::empty_funcs(n));
    }
    for n in [4096usize, 16_384] {
        put(&format!("empty-funcs-escaped-{n}.wasm"), &format!("empty_funcs_escaped x{n}"), &shapes::empty_funcs_escaped(n));
    }
    let (echo, _) = shapes::scaled(&|n| shapes::echo_verb(n, None), MIB);
    put("echo-1MiB.wasm", "echo verb, 1 MiB", &echo);
    put("burn-spin.wasm", "burner, spin", &shapes::burner(Burn::Spin));
    put("burn-mixed.wasm", "burner, mixed", &shapes::burner(Burn::Mixed));
    write_bulk_inputs(&dir);
    // The shapes VALIDATE accepts that the workerd driver also runs, flagged so the Node driver skips them.
    const ACCEPTED: [(&str, &[&str]); 10] = [
        ("live_values", &["4 KiB", "8 KiB", "16 KiB", "32 KiB", "64 KiB", "256 KiB", "512 KiB", "1 MiB", "2 MiB"]),
        ("many_locals", &["64 KiB", "256 KiB", "512 KiB", "1 MiB", "2 MiB"]),
        ("nested_globals", &["64 KiB", "256 KiB"]),
        ("import_list", &["64 KiB", "256 KiB"]),
        ("memories_many_modules", &["64 KiB", "256 KiB", "512 KiB"]),
        ("adapters_utf16_to_utf8", &["64 KiB", "256 KiB", "512 KiB", "1 MiB"]),
        ("adapters_latin1_wide", &["64 KiB", "256 KiB", "512 KiB", "1 MiB"]),
        ("adapters_opaque_alias", &["64 KiB", "256 KiB"]),
        ("nested_br_table", &["4 KiB", "8 KiB", "16 KiB", "32 KiB", "64 KiB", "256 KiB", "512 KiB", "1 MiB", "2 MiB"]),
        ("table_filled", &["64 KiB"]),
    ];
    let mut adversarial = Vec::new();
    for (shape, gen) in byte_shapes() {
        let Some((_, labels)) = ACCEPTED.iter().find(|(s, _)| *s == shape) else { continue };
        for (label, target) in size_targets(shape).into_iter().filter(|(l, _)| labels.contains(l)) {
            let (wasm, _) = shapes::scaled(gen.as_ref(), target);
            adversarial.push((format!("adv-{shape}-{}.wasm", label.replace(' ', "")), format!("{shape} {label}"), wasm));
        }
    }
    for d in [2_000usize, 5_000, 10_000, 15_000, 20_000, 25_000] {
        adversarial.push((format!("adv-nested_br_table_one-{d}.wasm"), format!("nested_br_table_one depth {d}"), shapes::nested_br_table_one(d)));
    }
    for d in [4usize, 6, 8, 10] {
        adversarial.push((format!("adv-instance_tree-{d}.wasm"), format!("instance_tree depth {d}"), shapes::instance_tree(d)));
    }
    for (file, name, wasm) in &adversarial {
        put(file, name, wasm);
    }
    for m in manifest.iter_mut().filter(|m| m["file"].as_str().is_some_and(|f| f.starts_with("adv-"))) {
        m["adversarial"] = json!(true);
    }
    std::fs::write(dir.join("manifest.json"), serde_json::to_string_pretty(&manifest).expect("json")).expect("manifest");
}

// The guards below run on every `cargo test` (they are not `#[ignore]`d), so a change to the pair's
// imports that the calibration drivers do not follow fails CI, not the next calibration window.

/// The native calibration's linker links both builds of the pair, as their outer host must.
#[test]
fn calibration_linker_links_both_builds() {
    let r = rig();
    let l = linker(&r.engine);
    for (name, c) in [("compiler", &r.compiler), ("runner", &r.runner)] {
        if let Err(e) = l.instantiate_pre(c) {
            panic!("calibrate.rs's linker() cannot link the {name} build; add what it imports: {e:#}");
        }
    }
}

/// `subject-kind` → `subjectKind`, the name jco gives a WIT function.
fn camel(kebab: &str) -> String {
    let mut out = String::new();
    let mut up = false;
    for ch in kebab.chars() {
        if ch == '-' {
            up = true;
        } else if up {
            out.extend(ch.to_uppercase());
            up = false;
        } else {
            out.push(ch);
        }
    }
    out
}

/// Whether `text` binds `name` as a quoted stub name (`'name'`) or a key or export (`name:`, `name =`).
fn binds(text: &str, name: &str) -> bool {
    if text.contains(&format!("'{name}'")) {
        return true;
    }
    text.match_indices(name).any(|(i, _)| {
        let before = text[..i].chars().next_back().is_none_or(|c| !(c.is_alphanumeric() || c == '_' || c == '$'));
        let rest = text[i + name.len()..].trim_start();
        before && (rest.starts_with(':') || (rest.starts_with('=') && !rest.starts_with("==")))
    })
}

/// The rest-act and restactd interfaces the runtime build imports, unversioned, each with its functions.
fn runner_host_imports() -> Vec<(String, Vec<String>)> {
    use wasmtime::component::types::ComponentItem;
    let r = rig();
    let mut out = Vec::new();
    for (name, item) in r.runner.component_type().imports(&r.engine) {
        if name.starts_with("wasi:") {
            continue;
        }
        let ComponentItem::ComponentInstance(inst) = item.ty else { panic!("{name} is not an instance import") };
        let fns = inst.exports(&r.engine).filter(|(_, i)| matches!(i.ty, ComponentItem::ComponentFunc(_))).map(|(f, _)| camel(f)).collect::<Vec<_>>();
        // An interface of types alone (`types`) has nothing for a driver to bind.
        if !fns.is_empty() {
            out.push((name.split('@').next().unwrap_or(name).to_string(), fns));
        }
    }
    assert!(!out.is_empty(), "the runtime build imports no rest-act or restactd interface");
    out
}

/// The Node and workerd drivers give the runtime build every rest-act and restactd function it imports;
/// jco refuses to instantiate a component with an import left undefined.
#[test]
fn calibration_js_drivers_bind_every_runner_import() {
    let dir = fixtures::repo_root().join("examples/wasm-runner/calibration");
    let read = |rel: &str| std::fs::read_to_string(dir.join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"));
    let lib = read("node/lib.mjs");
    let worker = read("workerd/worker.mjs");
    let mut missing = Vec::new();
    for (iface, fns) in runner_host_imports() {
        let key = format!("'{iface}':");
        // Node: lib.mjs maps the interface to a module (`fuel`, `host`) or to a stub family (`stubs.<x>`).
        let node = lib.split_once(&key).map(|(_, rest)| rest.split(',').next().unwrap_or("").trim().to_string());
        let node_text = match node.as_deref() {
            None => None,
            Some(m) => match m.strip_prefix("stubs.") {
                Some(fam) => read("node/imports/unstubbed.js").lines().find(|l| l.starts_with(&format!("export const {fam} ="))).map(str::to_string),
                None => Some(read(&format!("node/imports/{m}.js"))),
            },
        };
        // workerd: the entry runs from its key to the next line that opens another interface key.
        let worker_text = worker.split_once(&key).map(|(_, rest)| {
            let mut lines = rest.lines();
            let first = lines.next().unwrap_or("").to_string();
            lines.take_while(|l| !(l.trim_start().starts_with('\'') && l.contains("':"))).fold(first, |acc, l| acc + "\n" + l)
        });
        for (driver, text) in [("node", node_text), ("workerd", worker_text)] {
            match text {
                None => missing.push(format!("{driver}: no entry for {iface}")),
                Some(t) => missing.extend(fns.iter().filter(|f| !binds(&t, f)).map(|f| format!("{driver}: {iface}.{f}"))),
            }
        }
    }
    assert!(missing.is_empty(), "the calibration drivers do not bind these runner imports: {missing:?}");
}
