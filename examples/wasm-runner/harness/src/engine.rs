//! Engine configurations, the per-store state and the call helper shared by the outer host (which
//! runs the runner components) and the direct mode (which runs a verb the way restactd does).
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rand::rngs::StdRng;
use rand::SeedableRng;
use wasmtime::component::{HasSelf, Linker, ResourceTable};
use wasmtime::{Config, Engine, InstanceAllocationStrategy, PoolingAllocationConfig, ResourceLimiter, Store, Trap};
use wasmtime_wasi::cli::{IsTerminal, StdoutStream};
use wasmtime_wasi::p2::{OutputStream, Pollable, StreamError};
use wasmtime_wasi::{HostMonotonicClock, HostWallClock, WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

use crate::bindings::{rest_act::plugin, runner, PluginObjectComposeEventLlmHttpHandlerPre};
use crate::doubles::{Doubles, Trace};

/// restactd's engine shape (`wasm_exec/lifecycle.rs`): the component model, fuel and epoch
/// metering, the pinned proposal surface of ADR-0082 and the pooling allocator. The pool is part of
/// what restactd accepts: it refuses at compile time a module with more than one memory or table
/// and an instance that needs more than its per-instance size, so an oracle without it is looser than
/// restactd.
pub fn restactd_config() -> Config {
    let mut c = Config::new();
    c.wasm_component_model(true);
    c.epoch_interruption(true);
    c.consume_fuel(true);
    c.wasm_gc(false);
    c.wasm_function_references(false);
    c.wasm_exceptions(false);
    c.wasm_wide_arithmetic(false);
    c.wasm_component_model_async(false);
    c.wasm_component_model_map(false);
    c.wasm_threads(false);
    c.max_wasm_stack(1024 * 1024);
    let mut pool = PoolingAllocationConfig::default();
    pool.total_component_instances(1000);
    pool.total_core_instances(1000);
    pool.total_memories(256);
    pool.total_tables(256);
    pool.table_elements(100_000);
    pool.max_memory_size(512 * 1024 * 1024);
    c.allocation_strategy(InstanceAllocationStrategy::Pooling(pool));
    c
}

/// How long a call may run before the harness's own epoch deadline traps it: a runner that ignores
/// its fuel must fail a test, not hang it.
fn deadline_secs() -> u64 {
    std::env::var("WASM_RUNNER_TEST_DEADLINE_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(120)
}

/// An engine that ticks its epoch once a second for as long as the process lives.
pub fn ticking(engine: Engine) -> Engine {
    let e = engine.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(1));
        e.increment_epoch();
    });
    engine
}

/// The caps one store enforces. `denied` records that the limiter refused a growth, which is how a
/// trap is told apart from a memory-limit.
/// restactd's per-store cap on live host handles (`WasiLimits.handles`), applied to the table and to
/// the store's component handles.
pub const RESTACTD_HANDLES: usize = 10_000;

/// The first `cap` bytes of a guest's stderr. A write past the cap is accepted and dropped, never
/// failed: `MemoryOutputPipe` traps one, which would let a guest's own output trap the instance.
#[derive(Clone)]
pub struct Capture {
    cap: usize,
    buf: Arc<Mutex<Vec<u8>>>,
}

impl Capture {
    pub fn new(cap: usize) -> Self {
        Self { cap, buf: Default::default() }
    }

    pub fn contents(&self) -> Vec<u8> {
        self.buf.lock().map(|b| b.clone()).unwrap_or_default()
    }

    fn take(&self, bytes: &[u8]) {
        if let Ok(mut b) = self.buf.lock() {
            let room = self.cap.saturating_sub(b.len());
            b.extend_from_slice(&bytes[..bytes.len().min(room)]);
        }
    }
}

impl IsTerminal for Capture {
    fn is_terminal(&self) -> bool {
        false
    }
}

impl StdoutStream for Capture {
    fn async_stream(&self) -> Box<dyn tokio::io::AsyncWrite + Send + Sync> {
        Box::new(self.clone())
    }
    fn p2_stream(&self) -> Box<dyn OutputStream> {
        Box::new(self.clone())
    }
}

impl tokio::io::AsyncWrite for Capture {
    fn poll_write(self: std::pin::Pin<&mut Self>, _: &mut std::task::Context<'_>, buf: &[u8]) -> std::task::Poll<std::io::Result<usize>> {
        self.take(buf);
        std::task::Poll::Ready(Ok(buf.len()))
    }
    fn poll_flush(self: std::pin::Pin<&mut Self>, _: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: std::pin::Pin<&mut Self>, _: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

impl OutputStream for Capture {
    fn write(&mut self, bytes: bytes::Bytes) -> Result<(), StreamError> {
        self.take(&bytes);
        Ok(())
    }
    fn flush(&mut self) -> Result<(), StreamError> {
        Ok(())
    }
    fn check_write(&mut self) -> Result<usize, StreamError> {
        Ok(usize::MAX >> 1)
    }
}

#[async_trait::async_trait]
impl Pollable for Capture {
    async fn ready(&mut self) {}
}

pub struct Caps {
    pub memory: usize,
    pub denied: bool,
    /// The most committed memory the store reached.
    pub peak: usize,
    /// `total` and `peak` before the grow in flight, so a grow Wasmtime then refuses is not counted.
    before: (usize, usize),
    /// Committed bytes across every memory of the store, as restactd's limiter counts them.
    total: usize,
    /// Elements across every table of the store, held to one cap as restactd does.
    tables: usize,
}

impl Caps {
    pub fn new(memory: usize) -> Self {
        Self { memory, denied: false, peak: 0, before: (0, 0), total: 0, tables: 0 }
    }
}

impl ResourceLimiter for Caps {
    fn memory_growing(&mut self, current: usize, desired: usize, _max: Option<usize>) -> wasmtime::Result<bool> {
        let total = self.total.saturating_sub(current).saturating_add(desired);
        if total > self.memory {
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
    fn table_growing(&mut self, current: usize, desired: usize, _max: Option<usize>) -> wasmtime::Result<bool> {
        let tables = self.tables.saturating_add(desired.saturating_sub(current));
        if tables > 100_000 {
            self.denied = true;
            return Ok(false);
        }
        self.tables = tables;
        Ok(true)
    }
}

/// What a test chooses about the outer WASI: nothing in it depends on the host's real clocks or
/// entropy.
#[derive(Clone, Copy, Debug)]
pub struct Env {
    pub seed: u64,
    pub wall_ns: u64,
    pub mono_ns: u64,
    /// How far each clock read advances the reading. 0 freezes the clocks.
    pub tick_ns: u64,
    /// What the outer monotonic clock reports as its resolution.
    pub mono_resolution_ns: u64,
    /// Cut every monotonic-clock subscription to this many ns, as restactd's linker cuts one to
    /// the frame's wall deadline. The trace still records the duration the guest asked for.
    pub wait_clamp_ns: Option<u64>,
}

impl Default for Env {
    fn default() -> Self {
        Self { seed: 1, wall_ns: 1_700_000_000_000_000_000, mono_ns: 1_000_000_000, tick_ns: 1_000_000, mono_resolution_ns: 1_000_000, wait_clamp_ns: None }
    }
}

struct FixedWall(u64, u64, std::sync::atomic::AtomicU64);
struct FixedMono(u64, u64, u64, std::sync::atomic::AtomicU64);

impl HostWallClock for FixedWall {
    fn resolution(&self) -> Duration {
        Duration::from_millis(1)
    }
    fn now(&self) -> Duration {
        // One tick per read, so a guest that waits on the clock still makes progress.
        let n = self.2.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Duration::from_nanos(self.0 + n * self.1)
    }
}

impl HostMonotonicClock for FixedMono {
    fn resolution(&self) -> u64 {
        self.2
    }
    fn now(&self) -> u64 {
        let n = self.3.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.0 + n * self.1
    }
}

pub fn wasi_ctx(env: &Env) -> WasiCtx {
    wasi_ctx_capturing(env, None)
}

/// The outer WASI, with the guest's stderr kept in `stderr` when one is given (a sink otherwise).
pub fn wasi_ctx_capturing(env: &Env, stderr: Option<&Capture>) -> WasiCtx {
    let mut b = WasiCtxBuilder::new();
    if let Some(c) = stderr {
        b.stderr(c.clone());
    }
    b.wall_clock(FixedWall(env.wall_ns, env.tick_ns, Default::default()))
        .monotonic_clock(FixedMono(env.mono_ns, env.tick_ns, env.mono_resolution_ns, Default::default()))
        .secure_random(StdRng::seed_from_u64(env.seed))
        .insecure_random(StdRng::seed_from_u64(env.seed ^ 0x9e37_79b9))
        .insecure_random_seed(u128::from(env.seed))
        .build()
}

pub struct State {
    wasi: WasiCtx,
    table: ResourceTable,
    pub doubles: Doubles,
    pub caps: Caps,
    wait_clamp_ns: Option<u64>,
}

impl WasiView for State {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView { ctx: &mut self.wasi, table: &mut self.table }
    }
}


pub fn linker(engine: &Engine) -> wasmtime::Result<Linker<State>> {
    let mut l = Linker::<State>::new(engine);
    wasmtime_wasi::p2::add_to_linker_sync(&mut l)?;
    trace_monotonic_subscribes(&mut l)?;
    plugin::host::add_to_linker::<_, HasSelf<Doubles>>(&mut l, |s: &mut State| &mut s.doubles)?;
    plugin::compose::add_to_linker::<_, HasSelf<Doubles>>(&mut l, |s: &mut State| &mut s.doubles)?;
    plugin::object::add_to_linker::<_, HasSelf<Doubles>>(&mut l, |s: &mut State| &mut s.doubles)?;
    plugin::event::add_to_linker::<_, HasSelf<Doubles>>(&mut l, |s: &mut State| &mut s.doubles)?;
    plugin::identity::add_to_linker::<_, HasSelf<Doubles>>(&mut l, |s: &mut State| &mut s.doubles)?;
    plugin::llm::add_to_linker::<_, HasSelf<Doubles>>(&mut l, |s: &mut State| &mut s.doubles)?;
    // The runtime build imports `fuel` where a verb imports `compose`; a linker that offers both
    // serves either build, and a verb component can never name `fuel`.
    runner::restactd::wasm_runner::fuel::add_to_linker::<_, HasSelf<Doubles>>(&mut l, |s: &mut State| &mut s.doubles)?;
    plugin::request::add_to_linker::<_, HasSelf<Doubles>>(&mut l, |s: &mut State| &mut s.doubles)?;
    plugin::response::add_to_linker::<_, HasSelf<Doubles>>(&mut l, |s: &mut State| &mut s.doubles)?;
    Ok(l)
}

/// Record each monotonic-clock subscription in the trace, then do what the stock interface does, so
/// a test can see that a wait reached the outer clock. wasmtime-wasi links the interface once, at
/// `@0.2.12`, and a guest's import of any other 0.2.y resolves to it.
fn trace_monotonic_subscribes(l: &mut Linker<State>) -> wasmtime::Result<()> {
    use wasmtime::component::Resource;
    use wasmtime::StoreContextMut;
    use wasmtime_wasi::clocks::WasiClocksView as _;
    use wasmtime_wasi::p2::bindings::clocks::monotonic_clock::Host as _;
    use wasmtime_wasi::p2::DynPollable;
    l.allow_shadowing(true);
    let mut inst = l.instance("wasi:clocks/monotonic-clock@0.2.12")?;
    inst.func_wrap(
        "subscribe-duration",
        |mut c: StoreContextMut<'_, State>, (ns,): (u64,)| -> wasmtime::Result<(Resource<DynPollable>,)> {
            let st = c.data_mut();
            st.doubles.trace.0.push(format!("clock.subscribe-duration({ns})"));
            let ns = st.wait_clamp_ns.map_or(ns, |c| ns.min(c));
            Ok((st.clocks().subscribe_duration(ns)?,))
        },
    )?;
    inst.func_wrap(
        "subscribe-instant",
        |mut c: StoreContextMut<'_, State>, (when,): (u64,)| -> wasmtime::Result<(Resource<DynPollable>,)> {
            let st = c.data_mut();
            st.doubles.trace.0.push(format!("clock.subscribe-instant({when})"));
            let now = st.clocks().now()?;
            let ns = when.saturating_sub(now);
            let ns = st.wait_clamp_ns.map_or(ns, |c| ns.min(c));
            Ok((st.clocks().subscribe_duration(ns)?,))
        },
    )?;
    l.allow_shadowing(false);
    Ok(())
}

/// How a call ended, in the vocabulary the runner and restactd share.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inv {
    pub code: String,
    pub message: String,
}

impl Inv {
    pub fn new(code: &str, message: &str) -> Self {
        Self { code: code.into(), message: message.into() }
    }
}

/// The result of one call plus every interface call it made.
#[derive(Debug)]
pub struct Reply {
    pub result: Result<Vec<u8>, Inv>,
    pub trace: Trace,
}

impl Reply {
    pub fn ok(&self) -> &[u8] {
        match &self.result {
            Ok(b) => b,
            Err(e) => panic!("expected success, got {}: {}", e.code, e.message),
        }
    }
    pub fn err(&self) -> &Inv {
        match &self.result {
            Err(e) => e,
            Ok(b) => panic!("expected an error, got {} bytes: {:?}", b.len(), String::from_utf8_lossy(b)),
        }
    }
}

/// Outer failures that are not the guest's own answer. They get codes no real runner uses, so a
/// test that expects `trap` cannot pass on one by accident.
pub const OUTER_TRAP: &str = "harness-outer-trap";
pub const OUTER_SETUP: &str = "harness-setup";

/// A call's reply plus what the store saw: the guest's captured stderr, whether the limiter refused a
/// growth, the most memory the store committed, and the raw error when the call trapped.
pub struct Called {
    pub reply: Reply,
    pub stderr: Vec<u8>,
    pub denied: bool,
    pub peak: usize,
    pub trap: Option<wasmtime::Error>,
    /// The store's fuel when the call ended; `None` when the store had no fuel set.
    pub fuel_left: Option<u64>,
}

/// Extra linker bindings for one call, applied after the standard ones.
pub type LinkHook = std::sync::Arc<dyn Fn(&mut Linker<State>) -> wasmtime::Result<()> + Send + Sync>;

/// Run one frame. With `classify`, the store gets restactd's handle caps and a trap is mapped as
/// restactd maps it: a limiter denial first, then fuel, then any other trap.
#[allow(clippy::too_many_arguments)]
pub fn invoke(
    engine: &Engine,
    component: &wasmtime::component::Component,
    input: &[u8],
    env: &Env,
    doubles: Doubles,
    memory: usize,
    fuel: Option<u64>,
    classify: bool,
) -> Reply {
    invoke_called(engine, component, input, env, doubles, memory, fuel, classify, None).reply
}

/// `invoke`, keeping the guest's stderr (the first `capture` bytes) and the store's own facts.
#[allow(clippy::too_many_arguments)]
pub fn invoke_called(
    engine: &Engine,
    component: &wasmtime::component::Component,
    input: &[u8],
    env: &Env,
    doubles: Doubles,
    memory: usize,
    fuel: Option<u64>,
    classify: bool,
    capture: Option<usize>,
) -> Called {
    invoke_hooked(engine, component, input, env, doubles, memory, fuel, classify, capture, None)
}

/// `invoke_called` with extra linker bindings, e.g. a compose that lends fuel.
#[allow(clippy::too_many_arguments)]
pub fn invoke_hooked(
    engine: &Engine,
    component: &wasmtime::component::Component,
    input: &[u8],
    env: &Env,
    doubles: Doubles,
    memory: usize,
    fuel: Option<u64>,
    classify: bool,
    capture: Option<usize>,
    hook: Option<LinkHook>,
) -> Called {
    // The guest stack must fit the thread's: run on one sized for the largest stack tests ask for.
    let (engine, component, input) = (engine.clone(), component.clone(), input.to_vec());
    let env = *env;
    std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(move || invoke_here(&engine, &component, &input, &env, doubles, memory, fuel, classify, capture.map(Capture::new), hook))
        .expect("spawn")
        .join()
        .expect("the call thread panicked")
}

#[allow(clippy::too_many_arguments)]
fn invoke_here(
    engine: &Engine,
    component: &wasmtime::component::Component,
    input: &[u8],
    env: &Env,
    doubles: Doubles,
    memory: usize,
    fuel: Option<u64>,
    classify: bool,
    capture: Option<Capture>,
    hook: Option<LinkHook>,
) -> Called {
    let setup = |m: String| Called {
        reply: Reply { result: Err(Inv { code: OUTER_SETUP.into(), message: m }), trace: Trace::default() },
        stderr: Vec::new(),
        denied: false,
        peak: 0,
        trap: None,
        fuel_left: None,
    };
    let mut linker = match linker(engine) {
        Ok(l) => l,
        Err(e) => return setup(format!("{e:#}")),
    };
    if let Some(h) = &hook {
        if let Err(e) = h(&mut linker) {
            return setup(format!("{e:#}"));
        }
    }
    let mut store = Store::new(
        engine,
        State {
            wasi: wasi_ctx_capturing(env, capture.as_ref()),
            table: ResourceTable::new(),
            doubles,
            caps: Caps::new(memory),
            wait_clamp_ns: env.wait_clamp_ns,
        },
    );
    store.limiter(|s| &mut s.caps);
    if classify {
        // `classify` marks the restactd-shaped path, which holds the table and the store to the
        // handle cap as `instantiate_and_call` does.
        store.data_mut().table.set_max_capacity(RESTACTD_HANDLES);
        store.set_max_component_handles(RESTACTD_HANDLES);
    }
    store.set_epoch_deadline(deadline_secs());
    if let Some(f) = fuel {
        store.set_fuel(f).expect("fuel metering is on");
    }
    let pre = linker
        .instantiate_pre(component)
        .and_then(PluginObjectComposeEventLlmHttpHandlerPre::new);
    let run = pre.and_then(|pre| {
        let inst = pre.instantiate(&mut store)?;
        inst.call_invoke(&mut store, &input.to_vec())
    });
    let fuel_left = fuel.and_then(|_| store.get_fuel().ok());
    let trace = std::mem::take(&mut store.data_mut().doubles.trace);
    let (denied, peak) = (store.data().caps.denied, store.data().caps.peak);
    let mut trap = None;
    let result = match run {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(e)) => Err(Inv { code: e.code, message: e.message }),
        Err(e) if classify => {
            let inv = classify_trap(&store, &e);
            trap = Some(e);
            Err(inv)
        }
        Err(e) => {
            let inv = Inv { code: OUTER_TRAP.into(), message: format!("{e:#}") };
            trap = Some(e);
            Err(inv)
        }
    };
    Called { reply: Reply { result, trace }, stderr: capture.map(|c| c.contents()).unwrap_or_default(), denied, peak, trap, fuel_left }
}

/// Instantiate once and call `invoke` with each input in turn on that one instance. Only a test of
/// "the runner keeps no verdict between calls" wants this; a host gives every frame a fresh instance.
pub fn invoke_many(
    engine: &Engine,
    component: &wasmtime::component::Component,
    inputs: &[Vec<u8>],
    doubles: Doubles,
    memory: usize,
) -> Vec<Result<Vec<u8>, Inv>> {
    let (engine, component, inputs) = (engine.clone(), component.clone(), inputs.to_vec());
    std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(move || {
            let setup = |m: String| vec![Err(Inv { code: OUTER_SETUP.into(), message: m })];
            let linker = match linker(&engine) {
                Ok(l) => l,
                Err(e) => return setup(format!("{e:#}")),
            };
            let mut store = Store::new(
                &engine,
                State { wasi: wasi_ctx(&Env::default()), table: ResourceTable::new(), doubles, caps: Caps::new(memory), wait_clamp_ns: None },
            );
            store.limiter(|s| &mut s.caps);
            store.set_epoch_deadline(deadline_secs());
            let inst = match linker.instantiate_pre(&component).and_then(PluginObjectComposeEventLlmHttpHandlerPre::new).and_then(|p| p.instantiate(&mut store)) {
                Ok(i) => i,
                Err(e) => return setup(format!("{e:#}")),
            };
            inputs
                .iter()
                .map(|i| match inst.call_invoke(&mut store, i) {
                    Ok(Ok(b)) => Ok(b),
                    Ok(Err(e)) => Err(Inv { code: e.code, message: e.message }),
                    Err(e) => Err(Inv { code: OUTER_TRAP.into(), message: format!("{e:#}") }),
                })
                .collect()
        })
        .expect("spawn")
        .join()
        .expect("the call thread panicked")
}

fn classify_trap(store: &Store<State>, e: &wasmtime::Error) -> Inv {
    if store.data().caps.denied {
        return Inv::new("memory-limit", "memory limit exceeded");
    }
    if matches!(e.downcast_ref::<Trap>(), Some(Trap::OutOfFuel)) {
        return Inv::new("cpu-budget", "CPU budget exhausted");
    }
    // The wasm stack is bounded guest memory, so restactd answers unbounded recursion memory-limit.
    if matches!(e.downcast_ref::<Trap>(), Some(Trap::StackOverflow)) {
        return Inv::new("memory-limit", "memory limit exceeded");
    }
    // restactd words a trap by its Wasmtime code alone, never the backtrace, which carries the
    // verb's own function names.
    match e.downcast_ref::<Trap>() {
        Some(t) => Inv::new("trap", &format!("{t:?}")),
        None => Inv::new("trap", &e.to_string()),
    }
}
