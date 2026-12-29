//! Shared harness for the JS-runner tests that watch the runner's `monotonic-clock.now` reads: the real
//! `js_runner.wasm` under wasmtime with a shadowed clock import that records the store's fuel at every
//! read, a `log` import that records markers, and an optional trap in the clock at a chosen read after
//! the `hot` marker (what a deadline-enforcing embedder's clock import does).
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![allow(clippy::disallowed_methods)] // test code compiles the runner directly (ADR-0119 D1 pins production code)
use std::path::PathBuf;
use std::sync::OnceLock;
use wasmtime::component::{Component, Linker, Val};
use wasmtime::{Config, Engine, Store, StoreContextMut, Trap};
use wasmtime_wasi::{ResourceTable, WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

/// The seed every fuel-exact harness gives the runner's WASI random sources. QuickJS keys its hashes from
/// `wasi:random/random`, and a hash seed moves a chain's length and so the fuel; pinning it makes a figure exact for
/// the pristine and the patched runner alike, with no hook in the C. 64 bytes that never repeat within a cycle, so
/// no two key words of a draw are equal (a short cycle would be an unrealistically weak key).
pub const PINNED_SEED_BYTES: usize = 64;

/// The bytes `pinned_wasi` serves, so a cell can check they never repeat.
pub fn pinned_seed_bytes() -> Vec<u8> {
    (0..PINNED_SEED_BYTES).map(|i| (i as u8).wrapping_mul(149).wrapping_add(23)).collect()
}

/// A `WasiCtxBuilder` whose secure and insecure randomness are fixed. Production (`verb_wasi_ctx`) is never pinned.
pub fn pinned_wasi() -> WasiCtxBuilder {
    let bytes = pinned_seed_bytes();
    let mut b = WasiCtxBuilder::new();
    b.secure_random(wasmtime_wasi::Deterministic::new(bytes.clone()))
        .insecure_random(wasmtime_wasi::Deterministic::new(bytes))
        .insecure_random_seed(0x5eed_0fc0_ffee_1234_5678_9abc_def0_u128);
    b
}

/// The host's guest stack ceiling.
const HOST_GUEST_STACK_BYTES: usize = 1024 * 1024;

/// Reads from the first `log('hot')` call at which a script's clock trap ends the instance.
pub const HOT: &str = "hot";

pub struct St {
    wasi: WasiCtx,
    table: ResourceTable,
    reads: Vec<u64>,
    /// Every `log` call: the message, the store's fuel and the number of clock reads so far.
    logs: Vec<(String, u64, usize)>,
    marker: Option<usize>,
    trap_after_marker: Option<u64>,
}
impl WasiView for St {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView { ctx: &mut self.wasi, table: &mut self.table }
    }
}

#[derive(Debug)]
struct ClockTrap;
impl std::fmt::Display for ClockTrap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("test deadline in the clock import")
    }
}
impl std::error::Error for ClockTrap {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The call returned; the payload is the component's return value.
    Returned(String),
    /// The test's clock import ended the call.
    ClockTrap,
    /// The runner's own backstop (`unreachable`).
    Backstop,
    OutOfFuel,
    Other(String),
}

pub struct Run {
    pub outcome: Outcome,
    /// The answer's bytes when the call returned `ok`, None for a runner error or a trap.
    pub returned: Option<Vec<u8>>,
    /// Remaining fuel at each clock read.
    pub reads: Vec<u64>,
    /// Every `log` message with the fuel left and the reads seen when it was called.
    pub logs: Vec<(String, u64, usize)>,
    pub marker: Option<usize>,
    pub fuel_used: u64,
    /// Whether a second call on the same store failed in the engine, as it does for an instance that trapped.
    /// A call that returns is refused by the runner itself, as a guest `internal`, not here.
    pub reentry_trapped: bool,
}
impl Run {
    pub fn logged(&self, msg: &str) -> bool {
        self.logs.iter().any(|(m, _, _)| m == msg)
    }
    pub fn reads_after_marker(&self) -> usize {
        self.marker.map_or(0, |m| self.reads.len() - m)
    }
}

pub struct Opts {
    pub fuel: u64,
    /// `RESTACT_JS_MAX_TICKS`.
    pub ticks: Option<u32>,
    /// End the call in the clock import at this many reads after the `hot` marker.
    pub trap_after_marker: Option<u64>,
    /// The request input, the bytes after the script in the frame.
    pub input: Vec<u8>,
    /// Leave WASI randomness at the host's default (fresh per instance) instead of the pinned seed.
    pub fresh_random: bool,
}
impl Default for Opts {
    fn default() -> Self {
        Opts { fuel: 1_500_000_000, ticks: None, trap_after_marker: None, input: Vec::new(), fresh_random: false }
    }
}

pub fn runner_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm")
}

/// Removes cache entries of any other runner build or engine fingerprint, and temp files a crashed
/// writer left, so the directory holds one entry however often the runner changes.
fn prune_stale(dir: &std::path::Path, keep: &std::path::Path) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = e.path();
        let stale_tmp = path.extension().is_some_and(|x| x == "tmp")
            && e.metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > std::time::Duration::from_secs(600));
        let other_entry = path.extension().is_some_and(|x| x == "cwasm") && path != keep;
        if stale_tmp || other_entry {
            let _ = std::fs::remove_file(&path);
        }
    }
}

pub struct Shared {
    pub engine: Engine,
    pub component: Component,
    pub sha256: String,
}

/// The runner, or None when it is not built (a panic under `RESTACT_REQUIRE_JS=1`).
pub fn shared() -> Option<&'static Shared> {
    static S: OnceLock<Option<Shared>> = OnceLock::new();
    S.get_or_init(|| {
        let p = runner_path();
        let wasm = match std::fs::read(&p) {
            Ok(b) => b,
            Err(_) if std::env::var("RESTACT_REQUIRE_JS").as_deref() != Ok("1") => {
                eprintln!("skipping: js runner not built at {}", p.display());
                return None;
            }
            Err(e) => panic!("RESTACT_REQUIRE_JS=1 but js_runner.wasm unavailable: {e}"),
        };
        // The host gives a guest 1 MiB of stack (host/src/wasm_exec/lifecycle.rs, `engine_config`); wasmtime's default is 512 KiB, which
        // traps recursion the host's runner would end with its own stack limit.
        assert!(
            include_str!("../../src/wasm_exec/lifecycle.rs").contains("config.max_wasm_stack(1024 * 1024)"),
            "the host's guest stack ceiling moved: update HOST_GUEST_STACK_BYTES"
        );
        let mut cfg = Config::new();
        // nextest runs each test in its own process, so a parallel compile per process oversubscribes the CPUs (#1967).
        cfg.parallel_compilation(false);
        cfg.consume_fuel(true);
        cfg.max_wasm_stack(HOST_GUEST_STACK_BYTES);
        let engine = Engine::new(&cfg).unwrap();
        let digest: [u8; 32] = {
            use sha2::{Digest, Sha256};
            Sha256::digest(&wasm).into()
        };
        let sha256: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        // Disk-cache the compiled runner under target/test-compile-cache so every nextest process
        // deserializes instead of cold-compiling QuickJS single-threaded.
        let key = restact_cwasm::CacheKey::from_bytes(&[0x52; 32]).unwrap();
        let fp = restact_cwasm::Fingerprint::of(&engine);
        // A relative CARGO_TARGET_DIR is relative to where cargo ran, the workspace root; tests run from host/.
        let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
        let target_dir =
            std::env::var_os("CARGO_TARGET_DIR").map(|d| workspace.join(d)).unwrap_or_else(|| workspace.join("target"));
        let cache_dir = target_dir.join("test-compile-cache/js-runner-support");
        let cache_path = cache_dir.join(format!("{}-{sha256}.cwasm", fp.prefix()));
        let component = std::fs::read(&cache_path)
            .ok()
            .and_then(|entry| restact_cwasm::open(&engine, &key, &fp, &digest, &entry, |_, _| Ok::<(), &str>(())).ok())
            .map(|(c, _)| c)
            .unwrap_or_else(|| {
                let c = Component::new(&engine, &wasm).unwrap();
                if std::fs::create_dir_all(&cache_dir).is_ok() {
                    prune_stale(&cache_dir, &cache_path);
                    if let Ok(sealed) = restact_cwasm::seal(&key, &fp, &digest, &c, |_| Ok::<Vec<u8>, &str>(Vec::new()))
                    {
                        let tmp = cache_dir.join(format!(".{}-{sha256}.{}.tmp", fp.prefix(), std::process::id()));
                        if std::fs::write(&tmp, sealed).is_ok() {
                            let _ = std::fs::rename(&tmp, &cache_path);
                        }
                    }
                }
                c
            });
        Some(Shared { engine, component, sha256 })
    })
    .as_ref()
}

fn frame(script: &str, input: &[u8]) -> Val {
    let mut f = vec![0x52, 0x41, 0x01];
    f.extend_from_slice(&(script.len() as u32).to_le_bytes());
    f.extend_from_slice(script.as_bytes());
    f.extend_from_slice(input);
    Val::List(f.into_iter().map(Val::U8).collect())
}

pub fn run(sh: &Shared, script: &str, o: &Opts) -> Run {
    let mut linker = Linker::<St>::new(&sh.engine);
    wasmtime_wasi::p2::add_to_linker_sync(&mut linker).unwrap();
    linker.allow_shadowing(true);
    linker
        .instance("wasi:clocks/monotonic-clock@0.2.12")
        .unwrap()
        .func_wrap("now", |mut c: StoreContextMut<'_, St>, (): ()| -> wasmtime::Result<(u64,)> {
            let fuel = c.get_fuel()?;
            let st = c.data_mut();
            st.reads.push(fuel);
            if let (Some(m), Some(n)) = (st.marker, st.trap_after_marker) {
                if (st.reads.len() - m) as u64 >= n {
                    return Err(wasmtime::Error::new(ClockTrap));
                }
            }
            Ok((st.reads.len() as u64,))
        })
        .unwrap();
    linker.allow_shadowing(false);
    linker
        .instance("rest-act:plugin/host@0.1.0")
        .unwrap()
        .func_new("log", |mut c, _ty, args, _res| {
            let fuel = c.get_fuel()?;
            let st = c.data_mut();
            let msg = match args.last() {
                Some(Val::String(s)) => s.to_string(),
                _ => String::new(),
            };
            if msg == HOT && st.marker.is_none() {
                st.marker = Some(st.reads.len());
            }
            let n = st.reads.len();
            st.logs.push((msg, fuel, n));
            Ok(())
        })
        .unwrap();
    // Ungated probes: the runner checks the engine's stop in every import that takes an argument, so a script that ran on after a
    // stop cannot be seen through `log`. These three ambient identity reads take none. Each records the message of the
    // same name a script would log: `caller.isAnonymous()` is "hot" (and sets the marker), `caller.roles()` is "end" and
    // `caller.scopes()` is "after".
    {
        let mut identity = linker.instance("rest-act:plugin/identity@0.1.0").unwrap();
        for (import, msg) in [("is-anonymous", HOT), ("roles", "end"), ("scopes", "after")] {
            identity
                .func_new(import, move |mut c, _ty, _args, res| {
                    let fuel = c.get_fuel()?;
                    let st = c.data_mut();
                    if msg == HOT && st.marker.is_none() {
                        st.marker = Some(st.reads.len());
                    }
                    let n = st.reads.len();
                    st.logs.push((msg.to_string(), fuel, n));
                    res[0] = if import == "is-anonymous" { Val::Bool(false) } else { Val::List(Vec::new()) };
                    Ok(())
                })
                .unwrap();
        }
    }
    linker.define_unknown_imports_as_traps(&sh.component).unwrap();

    let mut wasi = if o.fresh_random { WasiCtxBuilder::new() } else { pinned_wasi() };
    if let Some(t) = o.ticks {
        wasi.env("RESTACT_JS_MAX_TICKS", t.to_string());
    }
    let st = St {
        wasi: wasi.build(),
        table: ResourceTable::new(),
        reads: Vec::new(),
        logs: Vec::new(),
        marker: None,
        trap_after_marker: o.trap_after_marker,
    };
    let mut store = Store::new(&sh.engine, st);
    store.set_fuel(o.fuel).unwrap();
    let instance = linker.instantiate(&mut store, &sh.component).expect("instantiate runner");
    let invoke = instance.get_func(&mut store, "invoke").expect("runner exports invoke");
    let mut out = [Val::Bool(false)];
    let call = invoke.call(&mut store, &[frame(script, &o.input)], &mut out);
    let returned = match (&call, &out[0]) {
        (Ok(()), Val::Result(Ok(Some(b)))) => match &**b {
            Val::List(l) => Some(l.iter().map(|v| if let Val::U8(x) = v { *x } else { 0 }).collect()),
            _ => None,
        },
        _ => None,
    };
    let outcome = match call {
        Ok(()) => Outcome::Returned(format!("{:?}", out[0])),
        Err(e) if e.downcast_ref::<ClockTrap>().is_some() => Outcome::ClockTrap,
        Err(e) => match e.downcast_ref::<Trap>() {
            Some(Trap::OutOfFuel) => Outcome::OutOfFuel,
            Some(Trap::UnreachableCodeReached) => Outcome::Backstop,
            _ => Outcome::Other(format!("{e:?}")),
        },
    };
    let fuel_used = o.fuel - store.get_fuel().unwrap_or(0);
    let reentry_trapped = {
        let mut out2 = [Val::Bool(false)];
        invoke.call(&mut store, &[frame("function invoke(i){ return 'again'; }", b"")], &mut out2).is_err()
    };
    let st = store.into_data();
    Run { outcome, returned, reads: st.reads, logs: st.logs, marker: st.marker, fuel_used, reentry_trapped }
}
