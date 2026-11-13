//! Calibration of the wasm-runner pair (ADR-0162 D13): compile time and peak memory against size,
//! the per-function and adversarial shapes, the runner's peak for the 32 MiB case, the in-runner hash
//! cost and inner fuel per second. These are measurements, not checks, so every test is `#[ignore]`:
//!
//! ```sh
//! CALIBRATION_RUN=run1 cargo test --release --manifest-path examples/wasm-runner/harness/Cargo.toml \
//!     --test calibrate -- --ignored --test-threads=1 --nocapture
//! ```
//!
//! Each test writes `calibration/runs/<CALIBRATION_RUN>/<item>.json`; `calibration/assemble.mjs` folds
//! two runs into `results.json`. Peaks are the largest total the outer store's limiter was asked to
//! grow the instance's linear memories to. Linear memory never shrinks and the instance is fresh, so
//! that is the instance's peak, and it does not depend on the engine that runs the component. Times
//! are wall clock around instantiate and call on an outer engine with fuel and epochs off.
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use wasm_runner_harness::bindings::{rest_act::plugin, PluginObjectComposeEventLlmPre};
use wasm_runner_harness::calibration_shapes::{self as shapes, Burn, Pair as Adapt};
use wasm_runner_harness::engine::{self, Env};
use wasm_runner_harness::frame::{self, Envelope, RunHeader};
use wasm_runner_harness::{artifact, fixtures, pool_shapes, Doubles};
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
}

impl ResourceLimiter for Peaks {
    fn memory_growing(&mut self, current: usize, desired: usize, _max: Option<usize>) -> wasmtime::Result<bool> {
        let total = self.total.saturating_sub(current).saturating_add(desired);
        if total > CAP {
            self.denied = true;
            return Ok(false);
        }
        self.total = total;
        self.peak = self.peak.max(total);
        Ok(true)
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
        let dir = artifact::dir();
        let no_pool_parity = std::env::var_os("CALIBRATION_VARIANT_DIR").map(|d| load(&engine, &PathBuf::from(d).join(artifact::COMPILER_FILE)));
        Rig { compiler: load(&engine, &dir.join(artifact::COMPILER_FILE)), runner: load(&engine, &dir.join(artifact::RUNNER_FILE)), no_pool_parity, engine }
    })
}

struct Meas {
    result: Result<Vec<u8>, (String, String)>,
    peak: usize,
    denied: bool,
    wall: Duration,
}

/// One frame into a fresh instance of `component`.
fn call(engine: &Engine, component: &Component, frame: &[u8]) -> Meas {
    let (engine, component, frame) = (engine.clone(), component.clone(), frame.to_vec());
    std::thread::Builder::new()
        .stack_size(64 * MIB)
        .spawn(move || {
            let l = linker(&engine);
            let mut store = Store::new(
                &engine,
                St { wasi: engine::wasi_ctx(&Env::default()), table: ResourceTable::new(), doubles: Doubles::default(), peaks: Peaks { total: 0, peak: 0, denied: false } },
            );
            store.limiter(|s| &mut s.peaks);
            let pre = l.instantiate_pre(&component).and_then(PluginObjectComposeEventLlmPre::new).expect("link");
            let t = Instant::now();
            let out = pre.instantiate(&mut store).and_then(|i| i.call_invoke(&mut store, &frame));
            let wall = t.elapsed();
            let result = match out {
                Ok(Ok(b)) => Ok(b),
                Ok(Err(e)) => Err((e.code, e.message)),
                Err(e) => Err(("trap".to_string(), format!("{e:#}").chars().take(200).collect())),
            };
            Meas { result, peak: store.data().peaks.peak, denied: store.data().peaks.denied, wall }
        })
        .expect("spawn")
        .join()
        .expect("the call thread panicked")
}

/// `call` repeated while it is quick (a second and third run), keeping every time and the first peak.
fn timed(engine: &Engine, component: &Component, frame: &[u8]) -> (Meas, Vec<f64>) {
    let first = call(engine, component, frame);
    let mut times = vec![ms(first.wall)];
    if first.wall < Duration::from_secs(3) {
        for _ in 0..2 {
            let again = call(engine, component, frame);
            assert_eq!(again.peak, first.peak, "a peak differs between identical calls");
            times.push(ms(again.wall));
        }
    }
    (first, times)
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
    let doc = json!({ "item": item, "load1_start": start_load, "load1_end": load1(), "data": body });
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
        Err((code, message)) => {
            v["accepted"] = json!(false);
            v["compiled"] = json!(!refused_by_count(&message));
            v["refusal"] = json!({ "code": code, "message": message.chars().take(160).collect::<String>() });
        }
    }
    eprintln!("  {name} @ {}: {}", wasm.len(), v);
    v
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

/// restactd's native compile of `wasm`, in a fresh process so an earlier compile's heap cannot hide
/// this one's growth: the resident set's high-water mark above its level before the compile. The child
/// runs in a cgroup capped at 8 GiB with no swap; a child the cap kills is recorded as over the cap.
fn native_compile(shape: &str, wasm: &[u8]) -> Value {
    if CAPPED.lock().map(|c| c.iter().any(|s| s == shape)).unwrap_or(false) {
        return json!({ "ok": false, "skipped": "a smaller size of this shape already hit the 8 GiB cap", "size_bytes": wasm.len() });
    }
    wait_for_memory();
    let file = std::env::temp_dir().join(format!("calibrate-native-{}.wasm", std::process::id()));
    std::fs::write(&file, wasm).expect("write the component");
    let out = std::process::Command::new("systemd-run")
        .args(["--user", "--scope", "-q", "-p", "MemoryMax=8G", "-p", "MemorySwapMax=0"])
        .arg(std::env::current_exe().expect("exe"))
        .args(["--ignored", "--exact", "calibrate_native_child", "--nocapture", "--test-threads=1"])
        .env("CALIBRATION_NATIVE_WASM", &file)
        .output()
        .expect("run the native child");
    let _ = std::fs::remove_file(&file);
    let found = String::from_utf8_lossy(&out.stdout).lines().find_map(|l| l.split_once("NATIVE-RESULT ").and_then(|(_, j)| serde_json::from_str(j).ok()));
    found.unwrap_or_else(|| {
        if let Ok(mut c) = CAPPED.lock() {
            c.push(shape.to_string());
        }
        json!({ "ok": false, "peak": ">8 GiB (capped)", "size_bytes": wasm.len(), "child_status": out.status.to_string() })
    })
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
        // The points between 32,752 and the count ceiling locate where the pool's instance-state check starts refusing.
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

#[test]
#[ignore = "measurement"]
fn calibrate_adversarial_shapes() {
    let r = rig();
    let l0 = load1();
    let adapt = |k: Adapt| move |n: usize| shapes::adapters(n, k);
    type Gen = Box<dyn Fn(usize) -> Vec<u8>>;
    let byte_shapes: Vec<(&str, Gen)> = vec![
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
    ];
    let only = std::env::var("CALIBRATION_SHAPES").ok();
    let mut points = Vec::new();
    for (shape, gen) in &byte_shapes {
        if only.as_deref().is_some_and(|o| !o.split(',').any(|s| s == *shape)) {
            continue;
        }
        // Below the brief's smallest size, so a size cap that fits a small budget can be read off.
        let small = [("4 KiB", 4 * KIB), ("8 KiB", 8 * KIB), ("16 KiB", 16 * KIB), ("32 KiB", 32 * KIB)];
        let probe = matches!(*shape, "nested_br_table" | "live_values");
        for (label, target) in small.into_iter().filter(|_| probe).chain(SIZES) {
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
    for (name, shape, n, wasm) in fixed {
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
    let cases: Vec<(String, Vec<u8>)> = [4096usize, 16_384, 32_752, 49_000]
        .iter()
        .flat_map(|n| {
            vec![
                (format!("empty_funcs x{n}, not instantiated"), shapes::empty_funcs(*n)),
                (format!("escaped x{n}, not instantiated"), shapes::empty_funcs_escaped(*n)),
                (format!("escaped x{n}, instantiated once"), pool_shapes::escaped_funcs(*n, 1)),
            ]
        })
        .collect();
    for (name, wasm) in cases {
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
    emit("translation_cost", l0, json!({ "variant_dir": std::env::var("CALIBRATION_VARIANT_DIR").ok(), "points": points }));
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
    for (name, wasm, cap, input) in cases {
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
    std::fs::write(dir.join("manifest.json"), serde_json::to_string_pretty(&manifest).expect("json")).expect("manifest");
}
