//! In-process Wasmtime executor — Phase 1 spike (milestones A–C).
//!
//! Responsibilities:
//!   * compile + introspect uploaded components (the upload pipeline calls these)
//!   * invoke a verb under wall-clock (epoch), CPU (fuel), and memory limits
//!   * **composition**: a running verb may call another via `compose.invoke`,
//!     subject to a declared call graph, depth/fan-out/cycle limits, capability
//!     attenuation, and a SINGLE fuel budget shared across the whole call tree.
//!
//! A std-based guest imports `wasi:*` even when unused; we satisfy those with an
//! EMPTY `WasiCtx` (no preopens, no env, no network) — linked but no authority.
//!
//! The linker is built once and an `InstancePre` is cached per component
//! (Milestone E-1), so the hot path only instantiates. Remaining Milestone E
//! simplification: capability attenuation is structural (every verb gets the
//! same minimal capability set) rather than a per-call intersection. Sub-verb
//! failures still surface as catchable structured errors rather than
//! hard-aborting the tree via trap, but their restact_code + HTTP status are
//! faithful to the frozen §Errors table (Milestone 0).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use wasmtime::component::{Component, Linker};
use wasmtime::{Config, Engine, InstanceAllocationStrategy, PoolingAllocationConfig, Store};
use wasmtime_wasi::{ResourceTable, WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

use crate::auth::Principal;
use crate::executors::Executor;
use crate::policy::{Action, Policy, Visibility};
use crate::quota::Quotas;
use crate::registry::{DeployedVerb, Registry, VerbInfo};
use crate::store::{now_unix, sha256_hex, DeploymentRecord, Store as VerbStore};

/// The attenuable capability set for an invocation (Milestone E-3). `host`
/// (logging) is always present; `compose` is the gated capability. The
/// effective set flows DOWN a composition tree as the intersection of each
/// node's GRANTED capabilities, so a descendant never exceeds an ancestor.
/// (With only `compose` today the intersection reduces to the per-node grant;
/// it generalizes to future capabilities — egress/kv — where a parent's lack
/// genuinely narrows a child.)
#[derive(Clone, Copy, Debug)]
pub struct CapSet {
    pub compose: bool,
}

impl CapSet {
    /// The full host grant (the ceiling for a request root).
    pub fn all() -> Self {
        Self { compose: true }
    }
    pub fn intersect(self, other: CapSet) -> Self {
        Self { compose: self.compose && other.compose }
    }
}

/// Does this import set declare the (gated) compose capability?
fn declares_compose(imports: &[String]) -> bool {
    imports.iter().any(|i| i.starts_with("rest-act:plugin/compose"))
}

// Host-side bindings for the `plugin-compose` world (host/.. -> ../wit). The
// reference host supports composition, so it binds the superset world (host +
// compose). It can still instantiate bare-`plugin` verbs: Wasmtime only wires
// the imports a component actually declares, so a verb that does not import
// `compose` simply never has it linked — deny-by-default falls out for free.
wasmtime::component::bindgen!({
    world: "plugin-compose",
    path: "../wit",
});

// `InvocationError` is brought into module scope by `bindgen!` (the world
// `use`s it); only `LogLevel` needs importing.
use rest_act::plugin::types::LogLevel;

/// A pre-instantiated verb component, ready to instantiate into a fresh store.
type VerbPre = Arc<PluginComposePre<HostState>>;

/// Shared execution context: the engine, the linker (built once), the cache of
/// per-component `InstancePre`s (keyed by content hash), and the registry. Cheap
/// to clone (all fields are `Arc`/`Copy`); threaded into every `HostState` so
/// composed sub-invocations reuse the same cache.
#[derive(Clone)]
struct ExecCtx {
    engine: Engine,
    linker: Arc<Linker<HostState>>,
    pre_cache: Arc<Mutex<HashMap<String, VerbPre>>>,
    registry: Arc<Registry>,
    tick_ms: u64,
}

impl ExecCtx {
    /// The cached pre-instantiation for a deployed verb, building and caching it
    /// on first use (keyed by the component's content hash, so identical
    /// components share one `InstancePre`).
    fn verb_pre(&self, dv: &DeployedVerb) -> std::result::Result<VerbPre, InvokeError> {
        let mut cache = self.pre_cache.lock().unwrap();
        if let Some(p) = cache.get(&dv.sha256) {
            return Ok(p.clone());
        }
        let ip = self
            .linker
            .instantiate_pre(&dv.component)
            .map_err(|e| InvokeError::Trap(e.to_string()))?;
        let pre = Arc::new(PluginComposePre::new(ip).map_err(|e| InvokeError::Trap(e.to_string()))?);
        cache.insert(dv.sha256.clone(), pre.clone());
        Ok(pre)
    }
}

/// Composition guard rails.
const MAX_DEPTH: usize = 8;
const MAX_FANOUT: u32 = 16;

/// A verb's invocation taxonomy (draft §HTTP Method Semantics).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerbKind {
    /// No observable side effects — invoked with `GET`, cacheable.
    Function,
    /// Possible side effects — invoked with `POST`.
    Action,
}

impl VerbKind {
    /// The HTTP method a verb of this kind is invoked with.
    pub fn method(self) -> &'static str {
        match self {
            VerbKind::Function => "GET",
            VerbKind::Action => "POST",
        }
    }

    /// The lower-case token used on the wire and in persisted records.
    pub fn as_str(self) -> &'static str {
        match self {
            VerbKind::Function => "function",
            VerbKind::Action => "action",
        }
    }

    pub fn from_str(s: &str) -> Self {
        if s == "function" {
            VerbKind::Function
        } else {
            VerbKind::Action
        }
    }
}

/// Why a deploy was rejected. Mapped to HTTP by the management plane.
#[derive(Debug)]
pub enum DeployError {
    /// The bytes are not a valid WebAssembly component.
    InvalidComponent(String),
    /// The component imports an interface outside the allow-list.
    DisallowedImport(String),
    /// The durable store could not persist the module or record.
    Io(String),
}

impl std::fmt::Display for DeployError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DeployError::InvalidComponent(m) => write!(f, "invalid component: {m}"),
            DeployError::DisallowedImport(i) => write!(f, "disallowed import: {i}"),
            DeployError::Io(m) => write!(f, "store error: {m}"),
        }
    }
}

impl std::error::Error for DeployError {}

/// Result of a successful deploy.
pub struct DeployInfo {
    pub sha256: String,
    pub imports: Vec<String>,
}

/// Split a route id into `(object_path, verb)` on the LAST colon. `demo:run` →
/// `("demo", "run")`; `docs/1:wordCount` → `("docs/1", "wordCount")`;
/// `:bulkImport` → `("", "bulkImport")` (unbound, service root).
pub fn split_route(route: &str) -> (&str, &str) {
    match route.rsplit_once(':') {
        Some((path, verb)) => (path, verb),
        None => ("", route),
    }
}

/// Interface-id prefixes a verb may import: our own interfaces, plus the WASI
/// interfaces Rust std pulls in (linked but populated empty -> no authority).
/// Authority-granting interfaces (`wasi:sockets`, `wasi:http`, ...) are absent,
/// so a module importing them is rejected at upload.
pub const ALLOWED_IMPORT_PREFIXES: &[&str] = &[
    "rest-act:plugin/",
    "wasi:cli/",
    "wasi:io/",
    "wasi:clocks/",
    "wasi:filesystem/",
    "wasi:random/",
];

/// Reject a module that imports any interface outside the allow-list. Returns
/// the offending interface id on rejection.
pub fn check_imports(names: &[String]) -> std::result::Result<(), String> {
    for name in names {
        let iface = name.split('@').next().unwrap_or(name); // strip @version
        if !ALLOWED_IMPORT_PREFIXES.iter().any(|p| iface.starts_with(p)) {
            return Err(name.clone());
        }
    }
    Ok(())
}

/// Resource limits for a single invocation (executor-native units).
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// CPU budget in Wasmtime fuel units.
    pub fuel: u64,
    /// Max linear memory in bytes.
    pub memory_bytes: usize,
    /// Wall-clock budget in milliseconds (enforced via epoch interruption).
    pub wall_clock_ms: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { fuel: 200_000_000, memory_bytes: 32 * 1024 * 1024, wall_clock_ms: 2_000 }
    }
}

/// Why an invocation ended without a normal value.
#[derive(Debug)]
pub enum InvokeError {
    /// Wall-clock (epoch) deadline exceeded.
    Timeout,
    /// Linear-memory cap exceeded (the limiter denied growth).
    OutOfMemory,
    /// This invocation's fuel was exhausted.
    OutOfFuel,
    /// The shared request budget (across the composition tree) was exhausted.
    BudgetExhausted,
    /// A composition rule was violated (undeclared edge, cycle, depth/fan-out).
    Composition(String),
    /// The requested verb is not deployed.
    NotFound,
    /// The guest returned a structured error.
    Guest { code: String, message: String },
    /// The HTTP method does not match the resolved verb's kind (function/action).
    MethodMismatch(VerbKind),
    /// The (anonymous) caller lacks credentials for a protected verb → 401.
    Unauthorized,
    /// The authenticated caller lacks permission for the verb → 403.
    Forbidden(String),
    /// The caller's per-tenant quota is exhausted → 429.
    Quota,
    /// A pre-mapped failure from an isolated worker process (carries the HTTP
    /// status + restact_code + detail the worker already computed).
    Remote { status: u16, code: String, detail: String },
    /// The guest trapped, or instantiation failed.
    Trap(String),
}

/// Per-`Store` host state.
struct HostState {
    // WASI (capability-denied) + memory limiter bookkeeping.
    wasi: WasiCtx,
    table: ResourceTable,
    max_memory: usize,
    oom: bool,
    // Shared execution context (engine, linker, pre-cache, registry).
    ctx: ExecCtx,
    /// Shared fuel pool for the entire call tree.
    pool: Arc<AtomicU64>,
    /// Verb ids currently on the call stack (for cycle/depth checks).
    call_stack: Arc<Mutex<Vec<String>>>,
    /// What THIS verb is permitted to call.
    allowed_calls: HashSet<String>,
    /// This verb's own id.
    verb: String,
    /// The request's caller principal (runs-as-caller; threaded down the tree).
    principal: Principal,
    /// This invocation's effective (attenuated) capability set (E-3).
    effective: CapSet,
    /// Sub-invocations this instance has started.
    fan_out: u32,
}

impl WasiView for HostState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView { ctx: &mut self.wasi, table: &mut self.table }
    }
}

impl wasmtime::ResourceLimiter for HostState {
    fn memory_growing(
        &mut self,
        _current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        if desired > self.max_memory {
            self.oom = true;
            Ok(false)
        } else {
            Ok(true)
        }
    }
    fn table_growing(
        &mut self,
        _current: usize,
        _desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        Ok(true)
    }
}

// The `types` interface declares no functions but bindgen still emits an empty
// Host trait.
impl rest_act::plugin::types::Host for HostState {}

// host.log — the only ambient capability in v1.
impl rest_act::plugin::host::Host for HostState {
    fn log(&mut self, level: LogLevel, message: String) {
        eprintln!("[guest {} log {level:?}] {message}", self.verb);
    }
}

// compose.invoke — gated, budgeted, deny-by-default composition.
impl rest_act::plugin::compose::Host for HostState {
    fn invoke(
        &mut self,
        verb: String,
        input: Vec<u8>,
    ) -> std::result::Result<Vec<u8>, InvocationError> {
        // Capability attenuation (E-3): this verb may compose only if `compose`
        // is in its EFFECTIVE (attenuated) capability set — even if its code
        // imports compose and the edge is declared.
        if !self.effective.compose {
            return Err(ie(
                "forbidden",
                format!("verb '{}' is not granted the compose capability", self.verb),
            ));
        }
        // Declared call graph (deny-by-default).
        if !self.allowed_calls.contains(&verb) {
            return Err(ie(
                "not-declared",
                format!("verb '{}' is not declared to call '{verb}'", self.verb),
            ));
        }
        // Fan-out cap for this instance (a composition bound → composition-cycle/508).
        if self.fan_out >= MAX_FANOUT {
            return Err(ie("composition-cycle", format!("max fan-out {MAX_FANOUT} exceeded")));
        }
        self.fan_out += 1;

        // Runs-as-caller: the composed verb is checked against the SAME caller,
        // and its authority is attenuated by THIS verb's effective set.
        match invoke_core(&self.ctx, &verb, input, &self.pool, &self.call_stack, &self.principal, self.effective)
        {
            Ok(bytes) => Ok(bytes),
            Err(e) => Err(invoke_error_to_ie(e)),
        }
    }
}

fn ie(code: &str, message: String) -> InvocationError {
    InvocationError { code: code.to_string(), message }
}

fn invoke_error_to_ie(e: InvokeError) -> InvocationError {
    match e {
        InvokeError::Timeout => ie("timeout", "sub-verb wall-clock deadline exceeded".into()),
        InvokeError::OutOfMemory => ie("memory-limit", "sub-verb memory limit exceeded".into()),
        InvokeError::OutOfFuel => ie("cpu-budget", "sub-verb CPU budget exhausted".into()),
        InvokeError::BudgetExhausted => {
            ie("cpu-budget", "shared request compute budget exhausted".into())
        }
        InvokeError::Composition(m) => ie("composition-cycle", m),
        InvokeError::NotFound => ie("not-found", "sub-verb not deployed".into()),
        InvokeError::Guest { code, message } => ie(&code, message),
        // Composition edges carry their own kind (call graph), not an HTTP
        // method, so a method mismatch cannot arise on a sub-invocation.
        InvokeError::MethodMismatch(k) => ie("method-not-allowed", format!("verb is a {k:?}")),
        InvokeError::Unauthorized => ie("unauthorized", "caller not authenticated for sub-verb".into()),
        InvokeError::Forbidden(m) => ie("forbidden", m),
        InvokeError::Quota => ie("quota", "per-tenant quota exhausted".into()),
        // A worker only runs a single request tree in its own process; a remote
        // error never appears on an in-process sub-invocation, but the match
        // must be exhaustive.
        InvokeError::Remote { code, detail, .. } => ie(&code, detail),
        InvokeError::Trap(m) => ie("trap", m),
    }
}

fn classify_trap(store: &Store<HostState>, err: wasmtime::Error) -> InvokeError {
    if store.data().oom {
        return InvokeError::OutOfMemory;
    }
    if let Some(trap) = err.downcast_ref::<wasmtime::Trap>() {
        return match trap {
            wasmtime::Trap::Interrupt => InvokeError::Timeout,
            wasmtime::Trap::OutOfFuel => InvokeError::OutOfFuel,
            _ => InvokeError::Trap(format!("{trap:?}")),
        };
    }
    InvokeError::Trap(err.to_string())
}

fn build_linker(engine: &Engine) -> Result<Linker<HostState>> {
    let mut linker = Linker::<HostState>::new(engine);
    wasmtime_wasi::p2::add_to_linker_sync(&mut linker)?;
    PluginCompose::add_to_linker::<_, wasmtime::component::HasSelf<HostState>>(&mut linker, |s| s)?;
    Ok(linker)
}

/// Instantiate + invoke `verb` from the registry, debiting the shared `pool`.
/// Used for both the request root and every composed sub-invocation.
fn invoke_core(
    ctx: &ExecCtx,
    route: &str,
    input: Vec<u8>,
    pool: &Arc<AtomicU64>,
    call_stack: &Arc<Mutex<Vec<String>>>,
    principal: &Principal,
    caller_caps: CapSet,
) -> std::result::Result<Vec<u8>, InvokeError> {
    // Resolve the verb by walking up the object-path hierarchy (draft
    // §Resolution). The concrete `route` is the call-stack identity, so two
    // distinct target objects sharing one `{id}` definition are not a cycle.
    let (object_path, verb) = split_route(route);
    let dv: Arc<DeployedVerb> = ctx.registry.resolve(object_path, verb).ok_or(InvokeError::NotFound)?;

    // Effective authority = caller's effective set ∩ this verb's GRANTED
    // capabilities (E-3). Flows down the tree; a descendant never exceeds an
    // ancestor.
    let effective = caller_caps.intersect(CapSet { compose: dv.granted_compose });

    // Authorization: execute is checked against the request's caller at EVERY
    // hop (runs-as-caller; ADR-0017). Anonymous denial → 401, otherwise 403.
    if !dv.policy.allows(Action::Execute, principal) {
        return Err(if principal.is_anonymous() {
            InvokeError::Unauthorized
        } else {
            InvokeError::Forbidden(format!("'{}' may not execute '{route}'", principal.label()))
        });
    }

    // Cycle + depth checks against the shared call stack.
    {
        let stack = call_stack.lock().unwrap();
        if stack.iter().any(|v| v == route) {
            return Err(InvokeError::Composition(format!(
                "cycle detected: '{route}' is already on the call stack"
            )));
        }
        if stack.len() >= MAX_DEPTH {
            return Err(InvokeError::Composition(format!(
                "max composition depth {MAX_DEPTH} exceeded"
            )));
        }
    }

    // Shared budget: this invocation may use at most what remains in the pool.
    let remaining = pool.load(Ordering::Relaxed);
    if remaining == 0 {
        return Err(InvokeError::BudgetExhausted);
    }
    let sub_fuel = remaining.min(dv.limits.fuel);

    // Cached pre-instantiation (linker built once at startup; InstancePre per
    // component). Built on first use for this component's content hash.
    let pre = ctx.verb_pre(&dv)?;

    let state = HostState {
        wasi: WasiCtxBuilder::new().build(),
        table: ResourceTable::new(),
        max_memory: dv.limits.memory_bytes,
        oom: false,
        ctx: ctx.clone(),
        pool: pool.clone(),
        call_stack: call_stack.clone(),
        allowed_calls: dv.allowed_calls.clone(),
        verb: route.to_string(),
        principal: principal.clone(),
        effective,
        fan_out: 0,
    };
    let mut store = Store::new(&ctx.engine, state);
    store.limiter(|s| s);
    let deadline = (dv.limits.wall_clock_ms / ctx.tick_ms).max(1);
    store.set_epoch_deadline(deadline);
    if let Err(e) = store.set_fuel(sub_fuel) {
        return Err(InvokeError::Trap(e.to_string()));
    }

    call_stack.lock().unwrap().push(route.to_string());

    let run = (|| {
        let plugin = pre.instantiate(&mut store).map_err(|e| classify_trap(&store, e))?;
        match plugin.call_invoke(&mut store, &input) {
            Ok(Ok(bytes)) => Ok(bytes),
            Ok(Err(g)) => Err(InvokeError::Guest { code: g.code, message: g.message }),
            Err(e) => Err(classify_trap(&store, e)),
        }
    })();

    // Debit the shared pool by what this invocation actually consumed.
    let after = store.get_fuel().unwrap_or(0);
    let consumed = sub_fuel.saturating_sub(after);
    let cur = pool.load(Ordering::Relaxed);
    pool.store(cur.saturating_sub(consumed), Ordering::Relaxed);

    call_stack.lock().unwrap().pop();
    run
}

/// The in-process Wasmtime executor: owns the shared execution context (engine,
/// linker, InstancePre cache, registry) and the durable store.
pub struct WasmtimeExecutor {
    ctx: ExecCtx,
    store: Arc<dyn VerbStore>,
    quotas: Quotas,
}

impl WasmtimeExecutor {
    /// Build the executor over `store`, rebuilding the in-memory verb index
    /// from the store's persisted deployments (durable restart).
    pub fn new(store: Arc<dyn VerbStore>) -> Result<Self> {
        let mut config = Config::new();
        config.wasm_component_model(true);
        config.epoch_interruption(true);
        config.consume_fuel(true);
        // In-process runtime hardening (E-4, ADR-0018). Cross-tenant
        // address-space isolation (OS process / microVM) is a deferred Executor
        // backend; this bounds blast radius and resource exhaustion in-process.
        config.max_wasm_stack(1024 * 1024); // 1 MiB guest stack ceiling (bound recursion DoS)
        // Pooling allocator: pre-reserved, bounded instance/memory pools with
        // guard regions — DoS resistance + deterministic memory. Generous,
        // tunable limits; falls back to on-demand if the pool can't initialize.
        let mut pool = PoolingAllocationConfig::default();
        pool.total_component_instances(1000);
        pool.total_core_instances(1000);
        pool.total_memories(256);
        pool.total_tables(256);
        pool.max_memory_size(128 * 1024 * 1024); // 128 MiB reservation per memory slot
        config.allocation_strategy(InstanceAllocationStrategy::Pooling(pool));
        let engine = match Engine::new(&config) {
            Ok(e) => e,
            Err(e) => {
                eprintln!("warning: pooling allocator unavailable ({e}); using on-demand");
                config.allocation_strategy(InstanceAllocationStrategy::OnDemand);
                Engine::new(&config)?
            }
        };

        let tick_ms = 10;
        {
            let engine = engine.clone();
            std::thread::spawn(move || loop {
                std::thread::sleep(std::time::Duration::from_millis(tick_ms));
                engine.increment_epoch();
            });
        }

        // Build the linker ONCE (wasi + host + compose); reused for every
        // per-component InstancePre.
        let linker = Arc::new(build_linker(&engine)?);
        let ctx = ExecCtx {
            engine,
            linker,
            pre_cache: Arc::new(Mutex::new(HashMap::new())),
            registry: Arc::new(Registry::new()),
            tick_ms,
        };
        let exec = Self { ctx, store, quotas: Quotas::from_env() };
        exec.load_from_store();
        Ok(exec)
    }

    /// Rebuild the in-memory resolution index from the durable store.
    fn load_from_store(&self) {
        let recs = match self.store.deployments() {
            Ok(r) => r,
            Err(e) => {
                eprintln!("warning: could not read deployments from store: {e}");
                return;
            }
        };
        let mut loaded = 0;
        for rec in &recs {
            match self.store.get_blob(&rec.sha256) {
                Ok(Some(bytes)) => match self.index_record(rec, &bytes) {
                    Ok(()) => loaded += 1,
                    Err(e) => eprintln!("warning: skip '{}': {e:?}", rec.route),
                },
                Ok(None) => eprintln!("warning: blob {} missing for '{}'", rec.sha256, rec.route),
                Err(e) => eprintln!("warning: blob read failed for '{}': {e}", rec.route),
            }
        }
        if loaded > 0 {
            // stderr, not stdout: a `--worker` process writes only its response to stdout.
            eprintln!("restored {loaded} verb(s) from {}", self.store.label());
        }
    }

    /// Compile stored bytes and insert into the in-memory index (no store write).
    fn index_record(&self, rec: &DeploymentRecord, bytes: &[u8]) -> std::result::Result<(), DeployError> {
        let component =
            self.compile(bytes).map_err(|e| DeployError::InvalidComponent(e.to_string()))?;
        let imports = self.import_names(&component);
        let limits = Limits {
            fuel: rec.fuel,
            memory_bytes: rec.memory_bytes,
            wall_clock_ms: rec.wall_clock_ms,
        };
        let allowed_calls: HashSet<String> = rec.allowed_calls.iter().cloned().collect();
        let policy = Policy {
            owner: rec.owner.clone(),
            read: Visibility::from_str(&rec.read),
            execute: Visibility::from_str(&rec.execute),
            write: Visibility::from_str(&rec.write),
        };
        let granted_compose = rec.granted_compose && declares_compose(&imports);
        let (object_path, verb) = split_route(&rec.route);
        self.ctx.registry.insert(
            object_path,
            verb,
            DeployedVerb {
                component,
                sha256: rec.sha256.clone(),
                kind: VerbKind::from_str(&rec.kind),
                limits,
                imports,
                allowed_calls,
                policy,
                granted_compose,
            },
        );
        Ok(())
    }

    /// Compile (and validate) component bytes — the AOT step run once at upload.
    pub fn compile(&self, bytes: &[u8]) -> Result<Component> {
        Ok(Component::from_binary(&self.ctx.engine, bytes)?)
    }

    /// The interface ids a component imports (e.g. `wasi:sockets/tcp@0.2.6`).
    pub fn import_names(&self, component: &Component) -> Vec<String> {
        component
            .component_type()
            .imports(&self.ctx.engine)
            .map(|(name, _item)| name.to_string())
            .collect()
    }

    // ---- Verb-property management plane (Milestone F-1) --------------------

    /// The resolved verb's authorization policy (for an access check).
    pub fn verb_policy(&self, route: &str) -> Option<Policy> {
        let (op, v) = split_route(route);
        self.ctx.registry.resolve(op, v).map(|dv| dv.policy.clone())
    }

    /// The resolved verb's component bytes + content hash (the `code` property).
    pub fn verb_code(&self, route: &str) -> Option<(Vec<u8>, String)> {
        let (op, v) = split_route(route);
        let dv = self.ctx.registry.resolve(op, v)?;
        let bytes = self.store.get_blob(&dv.sha256).ok().flatten()?;
        Some((bytes, dv.sha256.clone()))
    }

    /// The resolved verb's descriptor (the `meta` property).
    pub fn verb_info(&self, route: &str) -> Option<VerbInfo> {
        let (op, v) = split_route(route);
        self.ctx.registry.info(op, v)
    }

    /// Replace an existing verb's code, preserving its kind/limits/call-graph/
    /// policy/grant. Returns None if the verb does not exist.
    pub fn replace_code(
        &self,
        route: &str,
        wasm: &[u8],
    ) -> Option<std::result::Result<DeployInfo, DeployError>> {
        let (op, v) = split_route(route);
        let dv = self.ctx.registry.resolve(op, v)?;
        Some(self.deploy(
            route,
            wasm,
            dv.kind,
            dv.limits,
            dv.allowed_calls.clone(),
            "application/wasm",
            dv.policy.clone(),
            dv.granted_compose,
        ))
    }

    /// Replace a verb's policy, preserving its code/kind/limits/grant. Returns
    /// None if the verb does not exist.
    pub fn set_policy(
        &self,
        route: &str,
        policy: Policy,
    ) -> Option<std::result::Result<(), DeployError>> {
        let (op, v) = split_route(route);
        let dv = self.ctx.registry.resolve(op, v)?;
        let bytes = match self.store.get_blob(&dv.sha256) {
            Ok(Some(b)) => b,
            _ => return Some(Err(DeployError::Io("code blob missing".into()))),
        };
        Some(
            self.deploy(
                route,
                &bytes,
                dv.kind,
                dv.limits,
                dv.allowed_calls.clone(),
                "application/wasm",
                policy,
                dv.granted_compose,
            )
            .map(|_| ()),
        )
    }

    /// Remove a verb (its `code` property → the verb on that object). Returns
    /// true if it existed.
    pub fn remove(&self, route: &str) -> bool {
        let (op, v) = split_route(route);
        let removed = self.ctx.registry.remove_exact(op, v);
        if removed {
            let _ = self.store.delete_deployment(route);
        }
        removed
    }

    /// Deploy a verb from its component `wasm` bytes under route id `route`
    /// (e.g. `docs/{id}:wordCount`): validate (compile), enforce the import
    /// allow-list, persist (content-addressed blob + record), and index it.
    #[allow(clippy::too_many_arguments)]
    pub fn deploy(
        &self,
        route: &str,
        wasm: &[u8],
        kind: VerbKind,
        limits: Limits,
        allowed_calls: HashSet<String>,
        source_media_type: &str,
        policy: Policy,
        grant_compose: bool,
    ) -> std::result::Result<DeployInfo, DeployError> {
        // Validate + introspect.
        let component =
            self.compile(wasm).map_err(|e| DeployError::InvalidComponent(e.to_string()))?;
        let imports = self.import_names(&component);
        // Deny-by-default import allow-list.
        if let Err(bad) = check_imports(&imports) {
            return Err(DeployError::DisallowedImport(bad));
        }
        let sha256 = sha256_hex(wasm);
        // A grant can only WITHHOLD a declared capability, never add one.
        let granted_compose = declares_compose(&imports) && grant_compose;

        // Persist: content-addressed blob + deployment record.
        let mut calls: Vec<String> = allowed_calls.iter().cloned().collect();
        calls.sort();
        let rec = DeploymentRecord {
            route: route.to_string(),
            kind: kind.as_str().to_string(),
            sha256: sha256.clone(),
            fuel: limits.fuel,
            memory_bytes: limits.memory_bytes,
            wall_clock_ms: limits.wall_clock_ms,
            allowed_calls: calls,
            source_media_type: source_media_type.to_string(),
            created_at_unix: now_unix(),
            owner: policy.owner.clone(),
            read: policy.read.as_str().to_string(),
            execute: policy.execute.as_str().to_string(),
            write: policy.write.as_str().to_string(),
            granted_compose,
        };
        self.store.put_blob(&sha256, wasm).map_err(|e| DeployError::Io(e.to_string()))?;
        self.store.put_deployment(&rec).map_err(|e| DeployError::Io(e.to_string()))?;

        // Index in memory.
        let (object_path, verb) = split_route(route);
        self.ctx.registry.insert(
            object_path,
            verb,
            DeployedVerb {
                component,
                sha256: sha256.clone(),
                kind,
                limits,
                imports: imports.clone(),
                allowed_calls,
                policy,
                granted_compose,
            },
        );
        Ok(DeployInfo { sha256, imports })
    }

    /// Verb descriptors for the discovery document.
    pub fn descriptors(&self) -> Vec<VerbInfo> {
        self.ctx.registry.descriptors()
    }

    /// Resolve a route to its verb kind (function/action), for OPTIONS.
    pub fn resolve_kind(&self, route: &str) -> Option<VerbKind> {
        let (object_path, verb) = split_route(route);
        self.ctx.registry.resolve(object_path, verb).map(|dv| dv.kind)
    }

    /// Per-tenant quota check (for a backend that enforces quota out-of-band,
    /// e.g. the process-isolation backend that runs the verb in a worker).
    pub fn quota_exceeded(&self, principal: &str) -> bool {
        self.quotas.is_exceeded(principal)
    }

    /// Debit a tenant's quota by `fuel` compute units (and one invocation).
    pub fn quota_debit(&self, principal: &str, fuel: u64) {
        self.quotas.debit(principal, fuel);
    }

    /// Invoke a deployed verb as a request root. Resolves the verb (ancestor
    /// walk), enforces the function/action taxonomy against the request method
    /// (`required`), establishes the shared budget (from the verb's fuel limit)
    /// and an empty call stack, then runs it.
    pub fn invoke(
        &self,
        route: &str,
        required: Option<VerbKind>,
        principal: &Principal,
        input: Vec<u8>,
    ) -> std::result::Result<Vec<u8>, InvokeError> {
        let (object_path, verb) = split_route(route);
        let dv = self.ctx.registry.resolve(object_path, verb).ok_or(InvokeError::NotFound)?;
        if let Some(req) = required {
            if dv.kind != req {
                return Err(InvokeError::MethodMismatch(dv.kind));
            }
        }
        // Per-tenant quota: fail-closed BEFORE dispatch (C-3).
        let tenant = principal.label().to_string();
        if self.quotas.is_exceeded(&tenant) {
            return Err(InvokeError::Quota);
        }
        // Authorization (execute) is enforced uniformly in invoke_core, so it
        // also covers every composed sub-invocation against this caller. The
        // root starts with the full capability grant; attenuation narrows it
        // down the tree (E-3).
        let budget = dv.limits.fuel;
        let pool = Arc::new(AtomicU64::new(budget));
        let call_stack = Arc::new(Mutex::new(Vec::new()));
        let result = invoke_core(&self.ctx, route, input, &pool, &call_stack, principal, CapSet::all());
        // Debit the whole tree's compute against the caller's tenant.
        let consumed = budget.saturating_sub(pool.load(Ordering::Relaxed));
        self.quotas.debit(&tenant, consumed);
        result
    }
}

/// Adopt the `Executor` seam: the protocol layer holds `Arc<dyn Executor>`, so a
/// process/microVM-isolated (ADR-0018) or cloud backend can replace the
/// in-process implementation without touching the HTTP layer. Each method
/// delegates to the inherent implementation above.
impl Executor for WasmtimeExecutor {
    #[allow(clippy::too_many_arguments)]
    fn deploy(
        &self,
        route: &str,
        wasm: &[u8],
        kind: VerbKind,
        limits: Limits,
        allowed_calls: HashSet<String>,
        source_media_type: &str,
        policy: Policy,
        grant_compose: bool,
    ) -> std::result::Result<DeployInfo, DeployError> {
        WasmtimeExecutor::deploy(
            self, route, wasm, kind, limits, allowed_calls, source_media_type, policy, grant_compose,
        )
    }
    fn invoke(
        &self,
        route: &str,
        required: Option<VerbKind>,
        principal: &Principal,
        input: Vec<u8>,
    ) -> std::result::Result<Vec<u8>, InvokeError> {
        WasmtimeExecutor::invoke(self, route, required, principal, input)
    }
    fn descriptors(&self) -> Vec<VerbInfo> {
        WasmtimeExecutor::descriptors(self)
    }
    fn resolve_kind(&self, route: &str) -> Option<VerbKind> {
        WasmtimeExecutor::resolve_kind(self, route)
    }
    fn verb_policy(&self, route: &str) -> Option<Policy> {
        WasmtimeExecutor::verb_policy(self, route)
    }
    fn verb_code(&self, route: &str) -> Option<(Vec<u8>, String)> {
        WasmtimeExecutor::verb_code(self, route)
    }
    fn verb_info(&self, route: &str) -> Option<VerbInfo> {
        WasmtimeExecutor::verb_info(self, route)
    }
    fn replace_code(
        &self,
        route: &str,
        wasm: &[u8],
    ) -> Option<std::result::Result<DeployInfo, DeployError>> {
        WasmtimeExecutor::replace_code(self, route, wasm)
    }
    fn set_policy(
        &self,
        route: &str,
        policy: Policy,
    ) -> Option<std::result::Result<(), DeployError>> {
        WasmtimeExecutor::set_policy(self, route, policy)
    }
    fn remove(&self, route: &str) -> bool {
        WasmtimeExecutor::remove(self, route)
    }
}
