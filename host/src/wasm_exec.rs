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

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use wasmtime::component::{Component, Linker};
use wasmtime::{
    Caller, Config, Engine, Extern, InstanceAllocationStrategy, Memory, Module,
    PoolingAllocationConfig, Store,
};
use wasmtime_wasi::{ResourceTable, WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

use crate::auth::Principal;
use crate::executors::Executor;
use crate::policy::{Action, Policy, PropScope, PropertyDef, Visibility};
use crate::quota::Quotas;
use crate::registry::{DeployedVerb, Registry, VerbForm, VerbInfo};
use crate::store::{now_unix, sha256_hex, DeploymentRecord, PropertyDefRecord, Store as VerbStore};
use crate::sync::LockExt;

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
    /// Object-graph data access (the `object` interface; ADR-0023).
    pub data: bool,
}

impl CapSet {
    /// The full host grant (the ceiling for a request root).
    pub fn all() -> Self {
        Self { compose: true, data: true }
    }
    pub fn intersect(self, other: CapSet) -> Self {
        Self { compose: self.compose && other.compose, data: self.data && other.data }
    }
}

/// Does this import set declare the (gated) compose capability?
fn declares_compose(imports: &[String]) -> bool {
    imports.iter().any(|i| i.starts_with("rest-act:plugin/compose"))
}

/// Does this import set declare the (gated) object-data capability (ADR-0023)?
fn declares_data(imports: &[String]) -> bool {
    imports.iter().any(|i| i.starts_with("rest-act:plugin/object"))
}

/// Per-object data caps (ADR-0023 / review H-sec3): bound how much an object's
/// data plane can hold so an (anonymous) caller can't fill the store unbounded.
const MAX_OBJECT_KEYS: usize = 1024;
const MAX_OBJECT_BYTES: usize = 1024 * 1024; // 1 MiB of serialized attrs per object

/// Is `path` a client-addressable object path? Rejects the empty path, any path
/// in the reserved `@`-namespace (the internal `@shared/<def>` storage keys), and
/// any path with an empty segment. This is the confinement boundary for the data
/// plane and `object.get-at`: a client/verb must never name an internal storage
/// key directly and thereby bypass the declaring property's ACL (review C1/C2).
pub fn is_addressable_object_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('@')
        && !path.split('/').any(|seg| seg.is_empty())
}
// The host binds the SUPERSET world (host + compose + object), so it can
// instantiate verbs built against any of `plugin`, `plugin-compose`,
// `plugin-object`, or `plugin-object-compose`: Wasmtime only wires the imports a
// component actually declares, so a verb that imports neither `compose` nor
// `object` simply never has them linked — deny-by-default falls out for free.
wasmtime::component::bindgen!({
    world: "plugin-object-compose",
    path: "../wit",
});

// `InvocationError` is brought into module scope by `bindgen!` (the world
// `use`s it); only `LogLevel` needs importing.
use rest_act::plugin::types::LogLevel;

/// A pre-instantiated verb component, ready to instantiate into a fresh store.
type VerbPre = Arc<PluginObjectComposePre<HostState>>;

/// A freshly compiled verb artifact. Internal to the deploy/validation path; the
/// registry stores only the [`VerbForm`] and the runnable artifact is compiled
/// lazily and cached by content hash (PERF-C2).
enum VerbCode {
    Component(Component),
    Module(Module),
}

/// Shared execution context: the engine, the linker (built once), the cache of
/// per-component `InstancePre`s (keyed by content hash), and the registry. Cheap
/// to clone (all fields are `Arc`/`Copy`); threaded into every `HostState` so
/// composed sub-invocations reuse the same cache.
#[derive(Clone)]
struct ExecCtx {
    engine: Engine,
    linker: Arc<Linker<HostState>>,
    /// Core (non-component) linker for `restact`-ABI modules.
    core_linker: Arc<wasmtime::Linker<CoreState>>,
    pre_cache: Arc<Mutex<HashMap<String, VerbPre>>>,
    /// Lazily-compiled core (`restact`-ABI) modules, keyed by content hash.
    module_cache: Arc<Mutex<HashMap<String, Module>>>,
    registry: Arc<Registry>,
    /// The durable store — reached on the hot path for per-object attribute state.
    store: Arc<dyn VerbStore>,
    /// Per-storage-key write locks, so concurrent writers (e.g. a shared
    /// counter) serialize their load→run→persist cycle (no lost updates).
    locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    tick_ms: u64,
}

impl ExecCtx {
    /// Get-or-create the lock guarding a storage key.
    fn lock_for(&self, key: &str) -> Arc<Mutex<()>> {
        self.locks
            .lock_safe()
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    /// Fetch a verb's wasm bytes from the content-addressed store by hash.
    fn load_blob(&self, sha256: &str) -> std::result::Result<Vec<u8>, InvokeError> {
        match self.store.get_blob(sha256) {
            Ok(Some(b)) => Ok(b),
            Ok(None) => Err(InvokeError::Trap(format!("blob {sha256} missing from store"))),
            Err(e) => Err(InvokeError::Trap(format!("blob read failed: {e}"))),
        }
    }

    /// The cached pre-instantiation for a deployed COMPONENT verb. Compiles the
    /// component from its stored bytes on first use (lazy; PERF-C2) and caches
    /// the `InstancePre` by content hash, so identical components share one and
    /// the hot path only instantiates.
    fn verb_pre(&self, dv: &DeployedVerb) -> std::result::Result<VerbPre, InvokeError> {
        if dv.form != VerbForm::Component {
            return Err(InvokeError::Trap("verb_pre called on a core module".into()));
        }
        let mut cache = self.pre_cache.lock_safe();
        if let Some(p) = cache.get(&dv.sha256) {
            return Ok(p.clone());
        }
        let bytes = self.load_blob(&dv.sha256)?;
        let component = Component::from_binary(&self.engine, &bytes)
            .map_err(|e| InvokeError::Trap(e.to_string()))?;
        let ip = self
            .linker
            .instantiate_pre(&component)
            .map_err(|e| InvokeError::Trap(e.to_string()))?;
        let pre = Arc::new(PluginObjectComposePre::new(ip).map_err(|e| InvokeError::Trap(e.to_string()))?);
        cache.insert(dv.sha256.clone(), pre.clone());
        Ok(pre)
    }

    /// The compiled core (`restact`-ABI) MODULE for a deployed verb. Compiles
    /// from stored bytes on first use (lazy; PERF-C2) and caches by content hash.
    fn module_for(&self, dv: &DeployedVerb) -> std::result::Result<Module, InvokeError> {
        if dv.form != VerbForm::Module {
            return Err(InvokeError::Trap("module_for called on a component".into()));
        }
        let mut cache = self.module_cache.lock_safe();
        if let Some(m) = cache.get(&dv.sha256) {
            return Ok(m.clone());
        }
        let bytes = self.load_blob(&dv.sha256)?;
        let module = Module::from_binary(&self.engine, &bytes)
            .map_err(|e| InvokeError::Trap(e.to_string()))?;
        cache.insert(dv.sha256.clone(), module.clone());
        Ok(module)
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
    /// A property declaration conflicts with another verb's on the same object
    /// (ADR-0023 / review M-sec1) → 409.
    Conflict(String),
}

impl std::fmt::Display for DeployError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DeployError::InvalidComponent(m) => write!(f, "invalid component: {m}"),
            DeployError::DisallowedImport(i) => write!(f, "disallowed import: {i}"),
            DeployError::Io(m) => write!(f, "store error: {m}"),
            DeployError::Conflict(m) => write!(f, "conflict: {m}"),
        }
    }
}

impl std::error::Error for DeployError {}

/// Result of a successful deploy.
pub struct DeployInfo {
    pub sha256: String,
    pub imports: Vec<String>,
}

/// Inputs to [`deploy`](WasmtimeExecutor::deploy), bundled into one struct so the
/// `Executor` seam stays stable as new deploy-time knobs are added (capability
/// grants, output media type, …) — a positional-arg signature would otherwise
/// grow without bound across the trait, both backends, and every call site.
#[derive(Clone)]
pub struct DeployOptions {
    pub kind: VerbKind,
    pub limits: Limits,
    pub allowed_calls: HashSet<String>,
    /// Source language the code was authored in (MIME; ADR-0010).
    pub source_media_type: String,
    pub policy: Policy,
    /// Grant the (gated) compose capability if the component declares it (a
    /// grant can only WITHHOLD a declared capability, never add one).
    pub grant_compose: bool,
    /// Grant the (gated) object-data capability if the component declares it
    /// (ADR-0023). Same rule: a grant only ever withholds, never adds.
    pub grant_data: bool,
    /// Output media type the verb's invocation response carries (e.g.
    /// `text/html`). `None` → the default `application/octet-stream`.
    pub produces: Option<String>,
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

/// Is `bytes` a wasm **component** (vs. a plain core module)? Both start with the
/// `\0asm` preamble; bytes 6–7 are the layer (0 = core module, 1 = component).
fn is_component(bytes: &[u8]) -> bool {
    bytes.len() >= 8 && &bytes[0..4] == b"\0asm" && bytes[6] == 0x01 && bytes[7] == 0x00
}

/// The function names the `restact` core ABI exposes to a core (e.g.
/// browser-compiled AssemblyScript) verb. A core module may import ONLY these,
/// all under module `restact` — deny-by-default, the analog of the component
/// import allow-list. No `wasi:*`, no ambient `env`.
pub const RESTACT_IMPORTS: &[&str] = &[
    "input_len",
    "read_input",
    "write_output",
    "set_error",
    "log",
    "attr_len",
    "attr_read",
    "attr_set",
];

/// Import display ids (`<module>/<name>`) a core module declares.
fn core_import_names(module: &Module) -> Vec<String> {
    module.imports().map(|i| format!("{}/{}", i.module(), i.name())).collect()
}

/// Reject a core module importing anything outside the `restact` ABI. Returns
/// the offending `<module>/<name>` on rejection.
pub fn check_core_imports(names: &[String]) -> std::result::Result<(), String> {
    for name in names {
        let ok = name
            .strip_prefix("restact/")
            .map(|n| RESTACT_IMPORTS.contains(&n))
            .unwrap_or(false);
        if !ok {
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
    /// A write to a `final` (write-once) data property that is already set → 409.
    PropertyFinal(String),
    /// The caller's per-tenant quota is exhausted → 429.
    Quota,
    /// An object-data write exceeds a per-object size/key cap → 413 (ADR-0023).
    TooLarge(String),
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
    /// Object-data working state (ADR-0023), present only when this verb is
    /// granted the `object` capability. The snapshot is loaded once before the
    /// guest runs; writes are buffered and merged back on success — no store
    /// lock is held across `call_invoke` or a nested compose, so a
    /// composition-capable data verb cannot deadlock against its own tree.
    data: Option<ObjData>,
}

/// Loaded object-data state for one component invocation (ADR-0023).
struct ObjData {
    /// The concrete bound object (`this`) — the instance-attr storage key.
    object_path: String,
    /// The resolution-definition object — the `@shared/<def>` storage key.
    def_path: String,
    /// The verb's policy owner, for the `owner` subject matcher.
    owner: String,
    /// Declared data properties on this object, by name (ADR-0020).
    props: HashMap<String, PropertyDef>,
    /// `instance`-scoped snapshot, overlaid with this invocation's writes.
    instance_attrs: BTreeMap<String, String>,
    /// `shared`-scoped snapshot, overlaid with this invocation's writes.
    shared_attrs: BTreeMap<String, String>,
    /// Names written this invocation (per scope), merged back on success.
    wrote_instance: HashSet<String>,
    wrote_shared: HashSet<String>,
}

/// Persist an object-data verb's buffered writes (called only on a successful
/// invocation). Each storage key is locked *briefly* — reload, apply just the
/// keys this invocation wrote (so a concurrent writer of OTHER keys on the same
/// object is not clobbered), write back. Locks are never held across guest
/// execution or a nested invocation, so this cannot deadlock. Consistency is
/// last-writer-wins per key (the host advertises only `conditional`; ADR-0013).
fn persist_object_data(ctx: &ExecCtx, d: &ObjData) {
    // Merge one scope's written keys onto a FRESH reload, under a brief lock.
    // A reload I/O error must NOT default to an empty map — that would make the
    // write-back erase every other key on the object (review M-int1). Bail and
    // log instead; a `put_attrs` failure after a successful invocation is logged
    // (stderr; worker-stdout is sacred) rather than silently dropped.
    let merge = |key: &str, written: &HashSet<String>, src: &BTreeMap<String, String>| {
        let _g = ctx.lock_for(key);
        let _held = _g.lock_safe();
        let mut fresh = match ctx.store.get_attrs(key) {
            Ok(m) => m,
            Err(e) => {
                eprintln!("warning: object-data persist skipped for '{key}' (reload failed: {e})");
                return;
            }
        };
        for name in written {
            if let Some(v) = src.get(name) {
                fresh.insert(name.clone(), v.clone());
            }
        }
        if let Err(e) = ctx.store.put_attrs(key, &fresh) {
            eprintln!("warning: object-data persist failed for '{key}': {e}");
        }
    };
    if !d.wrote_instance.is_empty() {
        merge(&d.object_path, &d.wrote_instance, &d.instance_attrs);
    }
    if !d.wrote_shared.is_empty() {
        let key = format!("@shared/{}", d.def_path);
        merge(&key, &d.wrote_shared, &d.shared_attrs);
    }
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

// object.get / object.set — gated, ACL- and scope-aware data access (ADR-0023).
// The interface is only linked for verbs whose world imports `object`, and is
// additionally gated on the EFFECTIVE (attenuated) capability set, mirroring
// `compose`. Reads/writes operate on the bound object `this`; the per-property
// scope (`instance`/`shared`), `final`, and read/write ACLs are enforced by the
// shared `prop_read`/`prop_write_check` decision logic against the runs-as-caller
// principal.
impl rest_act::plugin::object::Host for HostState {
    fn get(&mut self, name: String) -> Option<String> {
        // Attenuation: only reachable if `object` is in the effective set.
        if !self.effective.data {
            return None;
        }
        let principal = &self.principal;
        let d = self.data.as_ref()?;
        prop_read(&d.props, principal, &d.owner, &d.instance_attrs, &d.shared_attrs, &name)
    }

    fn set(&mut self, name: String, value: String) -> std::result::Result<(), InvocationError> {
        if !self.effective.data {
            return Err(ie(
                "forbidden",
                format!("verb '{}' is not granted the object-data capability", self.verb),
            ));
        }
        let principal = &self.principal;
        let d = match self.data.as_mut() {
            Some(d) => d,
            None => return Err(ie("forbidden", "object-data state unavailable".into())),
        };
        match prop_write_check(&d.props, principal, &d.owner, &d.instance_attrs, &d.shared_attrs, &name)
        {
            Ok(true) => {
                d.shared_attrs.insert(name.clone(), value);
                d.wrote_shared.insert(name);
                Ok(())
            }
            Ok(false) => {
                d.instance_attrs.insert(name.clone(), value);
                d.wrote_instance.insert(name);
                Ok(())
            }
            Err(Deny::Forbidden(m)) => Err(ie("forbidden", m)),
            Err(Deny::PropertyFinal(m)) => Err(ie("property-final", m)),
        }
    }

    fn get_at(&mut self, path: String, name: String) -> Option<String> {
        // Attenuation + deny-by-default, same as get/set.
        if !self.effective.data {
            return None;
        }
        // A verb may not name an internal storage key (e.g. `@shared/<def>`)
        // directly and read it ACL-free — that would bypass the declaring
        // property's read ACL (review C1/C2). Shared properties are reachable
        // only by their declared name on an addressable object (handled below).
        if !is_addressable_object_path(&path) || is_reserved_property(&name) {
            return None;
        }
        let principal = &self.principal;
        // Resolve the property's declaration at the TARGET path (which may be an
        // ancestor or any other object), apply its read ACL against the
        // runs-as-caller principal, and read the value from the right scope.
        match self.ctx.registry.resolve_property(&path, &name) {
            Some((p, owner, def_path)) => {
                if !p.acl.allows_read(principal, &owner) {
                    return None;
                }
                let key = if p.scope == PropScope::Shared {
                    format!("@shared/{def_path}")
                } else {
                    path
                };
                self.ctx.store.get_attrs(&key).ok()?.get(&name).cloned()
            }
            // Undeclared → instance-scoped, public-read (same default as `get`).
            None => self.ctx.store.get_attrs(&path).ok()?.get(&name).cloned(),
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
        InvokeError::PropertyFinal(m) => ie("property-final", m),
        InvokeError::Quota => ie("quota", "per-tenant quota exhausted".into()),
        InvokeError::TooLarge(m) => ie("object-too-large", m),
        // A worker only runs a single request tree in its own process; a remote
        // error never appears on an in-process sub-invocation, but the match
        // must be exhaustive.
        InvokeError::Remote { code, detail, .. } => ie(&code, detail),
        InvokeError::Trap(m) => ie("trap", m),
    }
}

/// Map a trap (plus the limiter's `oom` flag) to an `InvokeError`. Shared by the
/// component and core-module paths, which carry different `Store` state types.
fn classify_trap_inner(oom: bool, err: wasmtime::Error) -> InvokeError {
    if oom {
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

fn classify_trap(store: &Store<HostState>, err: wasmtime::Error) -> InvokeError {
    classify_trap_inner(store.data().oom, err)
}

fn build_linker(engine: &Engine) -> Result<Linker<HostState>> {
    let mut linker = Linker::<HostState>::new(engine);
    wasmtime_wasi::p2::add_to_linker_sync(&mut linker)?;
    PluginObjectCompose::add_to_linker::<_, wasmtime::component::HasSelf<HostState>>(&mut linker, |s| s)?;
    Ok(linker)
}

// ---- core (`restact`-ABI) module path -----------------------------------------
//
// AssemblyScript (and other languages that target plain core wasm) compile to a
// core MODULE, not a component. Such a verb exports `act_invoke()` and exchanges
// bytes with the host through host functions in the `restact` import module —
// the byte-level analog of the component `invoke(list<u8>) -> result<…>` plus
// `host.log` and per-object attribute access. It runs under the same Store-level
// fuel / epoch / memory limits and is leaf-only (no composition).

/// A host-side refusal of a data-property access (ADR-0020). Recorded by the
/// `attr_*` ABI and, after the guest returns, aborts the whole invocation.
#[derive(Clone)]
enum Deny {
    /// The caller's identity does not satisfy the property's write ACL → 403.
    Forbidden(String),
    /// A write to an already-set `final` (write-once) property → 409.
    PropertyFinal(String),
}

// ---- Shared property-access decision logic (ADR-0020 / ADR-0023) -----------
// Pure functions over the loaded attribute maps, used by BOTH the core-module
// `attr_*` ABI (CoreState) and the component `object` interface (HostState), so
// scope/ACL/`final` semantics are defined once. The I/O lifecycle (load, lock,
// persist) is NOT shared — each execution path owns its own (the core path
// holds a lock across the whole invocation; the composition-capable component
// path must not, to avoid deadlock — see ObjData / persist_object_data).

/// `$`-prefixed names are RESERVED system fields (concepts.md §13, e.g. `$owner`).
/// The host manages them; they are never readable or writable by a guest verb or
/// a data-plane client, and never appear in an object's representation.
pub fn is_reserved_property(name: &str) -> bool {
    name.starts_with('$')
}

/// The value of property `name` honoring its scope and read ACL, or `None` if
/// absent or read-denied. Undeclared properties default to instance-scoped,
/// public-read (backward compatible). Reserved (`$`-prefixed) names read as None.
fn prop_read(
    props: &HashMap<String, PropertyDef>,
    principal: &Principal,
    owner: &str,
    instance: &BTreeMap<String, String>,
    shared: &BTreeMap<String, String>,
    name: &str,
) -> Option<String> {
    if is_reserved_property(name) {
        return None;
    }
    match props.get(name) {
        Some(p) => {
            if !p.acl.allows_read(principal, owner) {
                return None;
            }
            let map = if p.scope == PropScope::Shared { shared } else { instance };
            map.get(name).cloned()
        }
        None => instance.get(name).cloned(),
    }
}

/// Decide whether a write to property `name` is permitted. On success returns
/// whether the property is `shared`-scoped (so the caller routes the value to
/// the right map); on refusal returns the `Deny`. Undeclared properties default
/// to instance-scoped, mutable, write-allowed.
fn prop_write_check(
    props: &HashMap<String, PropertyDef>,
    principal: &Principal,
    owner: &str,
    instance: &BTreeMap<String, String>,
    shared: &BTreeMap<String, String>,
    name: &str,
) -> Result<bool, Deny> {
    if is_reserved_property(name) {
        return Err(Deny::Forbidden(format!("'{name}' is a reserved system field")));
    }
    match props.get(name) {
        Some(p) => {
            if !p.acl.allows_write(principal, owner) {
                return Err(Deny::Forbidden(format!(
                    "'{}' may not write property '{name}'",
                    principal.label()
                )));
            }
            let is_shared = p.scope == PropScope::Shared;
            let present = if is_shared {
                shared.contains_key(name)
            } else {
                instance.contains_key(name)
            };
            if p.final_ && present {
                return Err(Deny::PropertyFinal(format!(
                    "property '{name}' is final (write-once) and already set"
                )));
            }
            Ok(is_shared)
        }
        None => Ok(false),
    }
}

/// Per-`Store` state for a core-module invocation.
struct CoreState {
    max_memory: usize,
    oom: bool,
    /// The request body, delivered to the guest via `read_input`.
    input: Vec<u8>,
    /// The guest's response, set via `write_output`.
    output: Vec<u8>,
    /// A structured guest error `{code, message}`, set via `set_error`.
    error: Option<(String, String)>,
    /// The verb id, for log prefixes.
    verb: String,
    /// The caller, for per-property ACL evaluation (runs-as-caller).
    principal: Principal,
    /// The verb's policy owner, for the `owner` subject matcher.
    owner: String,
    /// Declared data properties on this object, by name (ADR-0020).
    props: HashMap<String, PropertyDef>,
    /// `instance`-scoped attribute state (keyed by the concrete object path).
    instance_attrs: BTreeMap<String, String>,
    /// `shared`-scoped attribute state (keyed by the definition object).
    shared_attrs: BTreeMap<String, String>,
    instance_dirty: bool,
    shared_dirty: bool,
    /// A recorded ACL/final refusal that aborts the invocation on return.
    deny: Option<Deny>,
}

impl CoreState {
    /// Read an attribute, honoring its scope and read ACL. `None` if absent or
    /// read-denied. Undeclared properties default to instance-scoped, public.
    fn get_attr(&self, name: &str) -> Option<String> {
        prop_read(
            &self.props,
            &self.principal,
            &self.owner,
            &self.instance_attrs,
            &self.shared_attrs,
            name,
        )
    }

    /// Write an attribute, honoring scope + write ACL + `final`. On refusal it
    /// records `deny` and does not mutate (the invocation aborts on return).
    fn set_attr(&mut self, name: String, value: String) {
        match prop_write_check(
            &self.props,
            &self.principal,
            &self.owner,
            &self.instance_attrs,
            &self.shared_attrs,
            &name,
        ) {
            Ok(true) => {
                self.shared_attrs.insert(name, value);
                self.shared_dirty = true;
            }
            Ok(false) => {
                self.instance_attrs.insert(name, value);
                self.instance_dirty = true;
            }
            Err(d) => self.deny = Some(d),
        }
    }
}

impl wasmtime::ResourceLimiter for CoreState {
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

/// The guest's exported linear memory (the ABI passes (ptr,len) offsets into it).
fn caller_memory<T>(caller: &mut Caller<'_, T>) -> Option<Memory> {
    match caller.get_export("memory") {
        Some(Extern::Memory(m)) => Some(m),
        _ => None,
    }
}

/// Hard ceiling on a single host-side ABI buffer, as defence in depth on top of
/// the per-instance memory clamp below.
const MAX_ABI_BYTES: usize = 64 * 1024 * 1024;

/// Read a guest `(ptr, len)` region into an owned host buffer.
///
/// The length comes from untrusted guest code, so we MUST clamp the host-side
/// allocation: the wasm `ResourceLimiter` only governs the guest's own linear
/// memory, not these host `Vec`s, so `vec![0u8; len]` with a guest-chosen `len`
/// (e.g. `i32::MAX`) is an unbounded host allocation / OOM-DoS. Clamp to the
/// guest's actual memory size (it can't legitimately hand us more bytes than it
/// holds) and again to a fixed ceiling. A bad pointer/range still yields an
/// empty buffer rather than a host fault.
fn read_guest_bytes<T>(caller: &Caller<'_, T>, mem: &Memory, ptr: i32, len: i32) -> Vec<u8> {
    let cap = clamp_abi_len(len, mem.data_size(caller));
    let mut buf = vec![0u8; cap];
    if mem.read(caller, ptr as usize, &mut buf).is_err() {
        buf.clear();
    }
    buf
}

/// Clamp a guest-supplied ABI length to a safe HOST allocation size (SEC-C1):
/// never more than the guest's own linear memory (`mem_size`) — it can't hand us
/// more bytes than it holds — and never more than a fixed ceiling. A negative
/// length clamps to 0. Pure for unit testing.
fn clamp_abi_len(len: i32, mem_size: usize) -> usize {
    (len.max(0) as usize).min(mem_size).min(MAX_ABI_BYTES)
}

/// Build the core linker once: the 8 `restact.*` host functions. Bounds-checked
/// memory access; a bad pointer is a no-op rather than a host fault.
fn build_core_linker(engine: &Engine) -> Result<wasmtime::Linker<CoreState>> {
    let mut l = wasmtime::Linker::<CoreState>::new(engine);

    l.func_wrap("restact", "input_len", |caller: Caller<'_, CoreState>| -> i32 {
        caller.data().input.len() as i32
    })?;
    l.func_wrap("restact", "read_input", |mut caller: Caller<'_, CoreState>, ptr: i32| {
        let mem = match caller_memory(&mut caller) {
            Some(m) => m,
            None => return,
        };
        let input = caller.data().input.clone();
        let _ = mem.write(&mut caller, ptr as usize, &input);
    })?;
    l.func_wrap("restact", "write_output", |mut caller: Caller<'_, CoreState>, ptr: i32, len: i32| {
        let mem = match caller_memory(&mut caller) {
            Some(m) => m,
            None => return,
        };
        let buf = read_guest_bytes(&caller, &mem, ptr, len);
        caller.data_mut().output = buf;
    })?;
    l.func_wrap(
        "restact",
        "set_error",
        |mut caller: Caller<'_, CoreState>, cp: i32, cl: i32, mp: i32, ml: i32| {
            let mem = match caller_memory(&mut caller) {
                Some(m) => m,
                None => return,
            };
            let code = read_guest_bytes(&caller, &mem, cp, cl);
            let msg = read_guest_bytes(&caller, &mem, mp, ml);
            caller.data_mut().error = Some((
                String::from_utf8_lossy(&code).into_owned(),
                String::from_utf8_lossy(&msg).into_owned(),
            ));
        },
    )?;
    l.func_wrap("restact", "log", |mut caller: Caller<'_, CoreState>, level: i32, ptr: i32, len: i32| {
        let mem = match caller_memory(&mut caller) {
            Some(m) => m,
            None => return,
        };
        let buf = read_guest_bytes(&caller, &mem, ptr, len);
        eprintln!("[guest {} log {level}] {}", caller.data().verb, String::from_utf8_lossy(&buf));
    })?;
    l.func_wrap("restact", "attr_len", |mut caller: Caller<'_, CoreState>, np: i32, nl: i32| -> i32 {
        let mem = match caller_memory(&mut caller) {
            Some(m) => m,
            None => return -1,
        };
        let name = read_guest_bytes(&caller, &mem, np, nl);
        let name = String::from_utf8_lossy(&name).into_owned();
        // Read ACL + scope routing live in get_attr; a read-denied or absent
        // property reports -1 (absent).
        match caller.data().get_attr(&name) {
            Some(v) => v.len() as i32,
            None => -1,
        }
    })?;
    l.func_wrap(
        "restact",
        "attr_read",
        |mut caller: Caller<'_, CoreState>, np: i32, nl: i32, ptr: i32| {
            let mem = match caller_memory(&mut caller) {
                Some(m) => m,
                None => return,
            };
            let name = read_guest_bytes(&caller, &mem, np, nl);
            let name = String::from_utf8_lossy(&name).into_owned();
            let val = caller.data().get_attr(&name).unwrap_or_default();
            let _ = mem.write(&mut caller, ptr as usize, val.as_bytes());
        },
    )?;
    l.func_wrap(
        "restact",
        "attr_set",
        |mut caller: Caller<'_, CoreState>, np: i32, nl: i32, vp: i32, vl: i32| {
            let mem = match caller_memory(&mut caller) {
                Some(m) => m,
                None => return,
            };
            let name = read_guest_bytes(&caller, &mem, np, nl);
            let val = read_guest_bytes(&caller, &mem, vp, vl);
            // Write ACL, `final`, and scope routing live in set_attr; a refusal
            // records `deny` and aborts the invocation on return.
            caller.data_mut().set_attr(
                String::from_utf8_lossy(&name).into_owned(),
                String::from_utf8_lossy(&val).into_owned(),
            );
        },
    )?;
    Ok(l)
}

/// Instantiate + run a core (`restact`-ABI) verb. Loads the object's
/// `instance`- and `shared`-scoped attribute state, runs `act_invoke()` under
/// the shared limits, enforces per-property ACL/`final` (ADR-0020), and persists
/// mutations on success. A keyed lock serializes writers per storage key so
/// concurrent writes (e.g. a shared counter) don't lose updates. Returns
/// `(result, fuel_consumed)`.
#[allow(clippy::too_many_arguments)]
fn run_core_module(
    ctx: &ExecCtx,
    module: &Module,
    object_path: &str,
    def_path: &str,
    input: Vec<u8>,
    max_memory: usize,
    sub_fuel: u64,
    deadline: u64,
    verb_label: &str,
    principal: &Principal,
    owner: &str,
    props: HashMap<String, PropertyDef>,
) -> (std::result::Result<Vec<u8>, InvokeError>, u64) {
    // instance state lives at the concrete object; shared state at the
    // definition object (namespaced so the two never collide).
    let instance_key = object_path.to_string();
    let shared_key = format!("@shared/{def_path}");

    // Serialize writers across the load→run→persist cycle, per storage key
    // (sorted to avoid deadlock). Held until this function returns.
    let mut keys = vec![instance_key.clone()];
    if shared_key != instance_key {
        keys.push(shared_key.clone());
    }
    keys.sort();
    let lock_arcs: Vec<Arc<Mutex<()>>> = keys.iter().map(|k| ctx.lock_for(k)).collect();
    let _held: Vec<_> = lock_arcs.iter().map(|a| a.lock_safe()).collect();

    let instance_attrs = ctx.store.get_attrs(&instance_key).unwrap_or_default();
    let shared_attrs = ctx.store.get_attrs(&shared_key).unwrap_or_default();
    let state = CoreState {
        max_memory,
        oom: false,
        input,
        output: Vec::new(),
        error: None,
        verb: verb_label.to_string(),
        principal: principal.clone(),
        owner: owner.to_string(),
        props,
        instance_attrs,
        shared_attrs,
        instance_dirty: false,
        shared_dirty: false,
        deny: None,
    };
    let mut store = Store::new(&ctx.engine, state);
    store.limiter(|s| s);
    store.set_epoch_deadline(deadline);
    if let Err(e) = store.set_fuel(sub_fuel) {
        return (Err(InvokeError::Trap(e.to_string())), 0);
    }

    let result = (|| -> std::result::Result<Vec<u8>, InvokeError> {
        let instance = ctx
            .core_linker
            .instantiate(&mut store, module)
            .map_err(|e| classify_trap_inner(store.data().oom, e))?;
        let func = instance
            .get_typed_func::<(), ()>(&mut store, "act_invoke")
            .map_err(|e| InvokeError::Trap(format!("core verb missing act_invoke export: {e}")))?;
        func.call(&mut store, ()).map_err(|e| classify_trap_inner(store.data().oom, e))?;
        // A recorded ACL/final refusal aborts the invocation (nothing persists).
        if let Some(deny) = store.data().deny.clone() {
            return Err(match deny {
                Deny::Forbidden(m) => InvokeError::Forbidden(m),
                Deny::PropertyFinal(m) => InvokeError::PropertyFinal(m),
            });
        }
        if let Some((code, message)) = store.data().error.clone() {
            return Err(InvokeError::Guest { code, message });
        }
        Ok(store.data().output.clone())
    })();

    let consumed = sub_fuel.saturating_sub(store.get_fuel().unwrap_or(0));
    // Persist mutations only if the verb succeeded (each scope to its key).
    if result.is_ok() {
        if store.data().instance_dirty {
            let _ = ctx.store.put_attrs(&instance_key, &store.data().instance_attrs);
        }
        if store.data().shared_dirty {
            let _ = ctx.store.put_attrs(&shared_key, &store.data().shared_attrs);
        }
    }
    (result, consumed)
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
    // resolve_def also yields the DEFINITION path (the pattern, e.g. `counters/{id}`)
    // — the object a `shared` data property's single value is stored against.
    let (dv, def_path) =
        ctx.registry.resolve_def(object_path, verb).ok_or(InvokeError::NotFound)?;

    // Effective authority = caller's effective set ∩ this verb's GRANTED
    // capabilities (E-3). Flows down the tree; a descendant never exceeds an
    // ancestor.
    let effective =
        caller_caps.intersect(CapSet { compose: dv.granted_compose, data: dv.granted_data });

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
        let stack = call_stack.lock_safe();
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
    // Acquire so a concurrent debit (composed sub-invocation) is observed.
    let remaining = pool.load(Ordering::Acquire);
    if remaining == 0 {
        return Err(InvokeError::BudgetExhausted);
    }
    let sub_fuel = remaining.min(dv.limits.fuel);
    let deadline = (dv.limits.wall_clock_ms / ctx.tick_ms).max(1);

    call_stack.lock_safe().push(route.to_string());

    // Run under the verb's execution form. Both honor the same Store-level
    // fuel/epoch/memory limits; each reports the fuel it consumed.
    let (run, consumed): (std::result::Result<Vec<u8>, InvokeError>, u64) = match dv.form {
        VerbForm::Component => match ctx.verb_pre(&dv) {
            Err(e) => (Err(e), 0),
            Ok(pre) => {
                // Load the object-data snapshot ONLY for a verb granted `object`
                // (ADR-0023). Lock both keys briefly to read a consistent
                // snapshot, then release — no lock is held across the guest run
                // or a nested compose (deadlock-safe).
                let data = if effective.data {
                    let instance_key = object_path.to_string();
                    // Only touch the `@shared/<def>` key when this verb actually
                    // declares a shared property — otherwise the second read +
                    // parse is pure waste (review M-perf2; e.g. render-html).
                    let needs_shared =
                        dv.data_properties.iter().any(|p| p.scope == PropScope::Shared);
                    let shared_key = format!("@shared/{def_path}");
                    let mut keys = vec![instance_key.clone()];
                    if needs_shared && shared_key != instance_key {
                        keys.push(shared_key.clone());
                    }
                    keys.sort();
                    let locks: Vec<_> = keys.iter().map(|k| ctx.lock_for(k)).collect();
                    let guards: Vec<_> = locks.iter().map(|l| l.lock_safe()).collect();
                    let instance_attrs = ctx.store.get_attrs(&instance_key).unwrap_or_default();
                    let shared_attrs = if needs_shared {
                        ctx.store.get_attrs(&shared_key).unwrap_or_default()
                    } else {
                        BTreeMap::new()
                    };
                    drop(guards);
                    Some(ObjData {
                        object_path: instance_key,
                        def_path: def_path.clone(),
                        owner: dv.policy.owner.clone(),
                        props: dv
                            .data_properties
                            .iter()
                            .map(|p| (p.name.clone(), p.clone()))
                            .collect(),
                        instance_attrs,
                        shared_attrs,
                        wrote_instance: HashSet::new(),
                        wrote_shared: HashSet::new(),
                    })
                } else {
                    None
                };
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
                    data,
                };
                let mut store = Store::new(&ctx.engine, state);
                store.limiter(|s| s);
                store.set_epoch_deadline(deadline);
                if let Err(e) = store.set_fuel(sub_fuel) {
                    (Err(InvokeError::Trap(e.to_string())), 0)
                } else {
                    let r = (|| {
                        let plugin =
                            pre.instantiate(&mut store).map_err(|e| classify_trap(&store, e))?;
                        match plugin.call_invoke(&mut store, &input) {
                            Ok(Ok(bytes)) => Ok(bytes),
                            Ok(Err(g)) => Err(InvokeError::Guest { code: g.code, message: g.message }),
                            Err(e) => Err(classify_trap(&store, e)),
                        }
                    })();
                    // Persist buffered object-data writes only on success.
                    if r.is_ok() {
                        if let Some(d) = store.data().data.as_ref() {
                            persist_object_data(ctx, d);
                        }
                    }
                    let consumed = sub_fuel.saturating_sub(store.get_fuel().unwrap_or(0));
                    (r, consumed)
                }
            }
        },
        VerbForm::Module => match ctx.module_for(&dv) {
            Err(e) => (Err(e), 0),
            Ok(module) => {
                let props: HashMap<String, PropertyDef> =
                    dv.data_properties.iter().map(|p| (p.name.clone(), p.clone())).collect();
                run_core_module(
                    ctx,
                    &module,
                    object_path,
                    &def_path,
                    input,
                    dv.limits.memory_bytes,
                    sub_fuel,
                    deadline,
                    route,
                    principal,
                    &dv.policy.owner,
                    props,
                )
            }
        },
    };

    // Debit the shared pool by what this invocation actually consumed. Atomic
    // read-modify-write so concurrent debits within a tree can't lose updates and
    // overspend the shared budget (A-H4).
    let _ = pool.fetch_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
        Some(cur.saturating_sub(consumed))
    });

    call_stack.lock_safe().pop();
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

        // Build the linkers ONCE: the component linker (wasi + host + compose),
        // reused for every per-component InstancePre, and the core linker (the
        // `restact` byte ABI) for AssemblyScript-style core modules.
        let linker = Arc::new(build_linker(&engine)?);
        let core_linker = Arc::new(build_core_linker(&engine)?);
        let ctx = ExecCtx {
            engine,
            linker,
            core_linker,
            pre_cache: Arc::new(Mutex::new(HashMap::new())),
            module_cache: Arc::new(Mutex::new(HashMap::new())),
            registry: Arc::new(Registry::new()),
            store: store.clone(),
            locks: Arc::new(Mutex::new(HashMap::new())),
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

    /// Index stored bytes WITHOUT compiling (lazy; PERF-C2). The form comes from
    /// the wasm preamble (cheap), imports from the record. Only a record that
    /// predates persisted imports falls back to a one-time compile to recover
    /// them. The runnable artifact is compiled on first invocation.
    fn index_record(&self, rec: &DeploymentRecord, bytes: &[u8]) -> std::result::Result<(), DeployError> {
        let form = if is_component(bytes) { VerbForm::Component } else { VerbForm::Module };
        let imports = if !rec.imports.is_empty() {
            rec.imports.clone()
        } else {
            // Backward compatibility: older manifests didn't persist imports.
            let (_code, imports) = self.compile_code(bytes)?;
            imports
        };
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
        let granted_data = rec.granted_data && declares_data(&imports);
        let data_properties: Vec<PropertyDef> =
            rec.data_properties.iter().map(|p| p.to_def()).collect();
        let (object_path, verb) = split_route(&rec.route);
        self.ctx.registry.insert(
            object_path,
            verb,
            DeployedVerb {
                form,
                sha256: rec.sha256.clone(),
                kind: VerbKind::from_str(&rec.kind),
                limits,
                imports,
                allowed_calls,
                policy,
                granted_compose,
                granted_data,
                source_media_type: rec.source_media_type.clone(),
                produces: rec.produces.clone(),
                data_properties,
            },
        );
        Ok(())
    }

    /// Compile (and validate) component bytes — the AOT step run once at upload.
    pub fn compile(&self, bytes: &[u8]) -> Result<Component> {
        Ok(Component::from_binary(&self.ctx.engine, bytes)?)
    }

    /// Compile uploaded bytes into a runnable verb form plus its import display
    /// ids, detecting component vs. core module by the wasm preamble. Does NOT
    /// apply the import allow-list — callers run the form-appropriate check.
    fn compile_code(
        &self,
        bytes: &[u8],
    ) -> std::result::Result<(VerbCode, Vec<String>), DeployError> {
        if is_component(bytes) {
            let component =
                self.compile(bytes).map_err(|e| DeployError::InvalidComponent(e.to_string()))?;
            let imports = self.import_names(&component);
            Ok((VerbCode::Component(component), imports))
        } else {
            let module = Module::from_binary(&self.ctx.engine, bytes)
                .map_err(|e| DeployError::InvalidComponent(e.to_string()))?;
            let imports = core_import_names(&module);
            Ok((VerbCode::Module(module), imports))
        }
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
            DeployOptions {
                kind: dv.kind,
                limits: dv.limits,
                allowed_calls: dv.allowed_calls.clone(),
                source_media_type: dv.source_media_type.clone(),
                policy: dv.policy.clone(),
                grant_compose: dv.granted_compose,
                grant_data: dv.granted_data,
                produces: dv.produces.clone(),
            },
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
                DeployOptions {
                    kind: dv.kind,
                    limits: dv.limits,
                    allowed_calls: dv.allowed_calls.clone(),
                    source_media_type: dv.source_media_type.clone(),
                    policy,
                    grant_compose: dv.granted_compose,
                    grant_data: dv.granted_data,
                    produces: dv.produces.clone(),
                },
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

    // ---- Object data plane (the noun; ADR-0023) ----------------------------

    /// Read the instance-scoped data of a bare object as a name→value map,
    /// filtered to the properties `principal` may read (per-property ACL; an
    /// undeclared property defaults to public-read). `None` if the object has no
    /// stored data, or its path is not client-addressable. `shared`-scoped
    /// declared properties live under a separate `@shared/<def>` key and are NOT
    /// part of a concrete object's representation, so they are excluded here.
    pub fn object_get(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> Option<BTreeMap<String, String>> {
        // Reserved internal keys (e.g. `@shared/<def>`) are not addressable
        // objects; reading one directly would bypass the declaring property's
        // ACL (ADR-0023 / review C1+C2).
        if !is_addressable_object_path(object_path) {
            return None;
        }
        let attrs = self.ctx.store.get_attrs(object_path).unwrap_or_default();
        if attrs.is_empty() {
            return None;
        }
        let readable: BTreeMap<String, String> = attrs
            .into_iter()
            // Reserved system fields (e.g. `$owner`) are never part of the
            // representation (concepts §13 / ADR-0023).
            .filter(|(name, _)| !is_reserved_property(name))
            .filter(|(name, _)| match self.ctx.registry.resolve_property(object_path, name) {
                // Read-permitted, and not a shared property (those aren't part of
                // this concrete object's representation).
                Some((p, owner, _def)) => {
                    p.scope != PropScope::Shared && p.acl.allows_read(principal, &owner)
                }
                None => true, // undeclared → instance-scoped, public read
            })
            .collect();
        Some(readable)
    }

    /// Merge `incoming` into a bare object's instance-scoped data, honoring each
    /// property's write ACL, `final`, and scope, plus per-object size caps and
    /// the caller's quota. Held under the object's per-key lock so the
    /// read-modify-write is atomic.
    pub fn object_put(
        &self,
        object_path: &str,
        principal: &Principal,
        incoming: BTreeMap<String, String>,
    ) -> std::result::Result<(), InvokeError> {
        // Reserved internal keys are not writable through the data plane
        // (review C1: a `PUT /v1/@shared/<def>` would forge component-private
        // shared state, bypassing the declaring property's ACL/`final`).
        if !is_addressable_object_path(object_path) {
            return Err(InvokeError::Forbidden(
                "object path is empty or uses the reserved '@' namespace".into(),
            ));
        }
        // NOTE: per-tenant quota metering for client data-plane writes is applied
        // at the HTTP layer (`data_plane_op`), NOT here — host-initiated seeding
        // (`bootstrap_docs`) calls this method directly and must not consume a
        // tenant's quota (review H-sec3 + the bootstrap-quota regression).
        let lock = self.ctx.lock_for(object_path);
        let _held = lock.lock_safe();
        // A reload error must NOT default to empty — the write-back below would
        // then erase every other key on the object (review H1 / M-int1). Fail.
        let mut fresh = match self.ctx.store.get_attrs(object_path) {
            Ok(m) => m,
            Err(e) => return Err(InvokeError::Trap(format!("object reload failed: {e}"))),
        };
        // Object-level ownership (review M-sec2): the first writer owns the object
        // (`$owner`, a host-managed reserved field). An *undeclared* property may
        // be written only by the owner — so undeclared object data is no longer
        // world-writable once owned. (Under the anonymous-open default every
        // principal is `anonymous`, so this is transparent; it bites under auth.)
        // A *declared* property follows its own write ACL, which is authoritative.
        let caller = principal.label();
        let object_owner = fresh.get("$owner").cloned();
        for (name, _) in incoming.iter() {
            match self.ctx.registry.resolve_property(object_path, name) {
                Some((p, owner, _def)) => {
                    // `shared` state is single-valued on the definition object and
                    // not part of a concrete object's representation; it must be
                    // written through a verb's `object::set`, not the data plane
                    // (review H-sec1 — otherwise it misroutes to the instance key).
                    if p.scope == PropScope::Shared {
                        return Err(InvokeError::Forbidden(format!(
                            "property '{name}' is shared-scoped; write it through a verb"
                        )));
                    }
                    if !p.acl.allows_write(principal, &owner) {
                        return Err(InvokeError::Forbidden(format!(
                            "'{caller}' may not write property '{name}'"
                        )));
                    }
                    if p.final_ && fresh.contains_key(name) {
                        return Err(InvokeError::PropertyFinal(format!(
                            "property '{name}' is final (write-once) and already set"
                        )));
                    }
                }
                None => {
                    if is_reserved_property(name) {
                        return Err(InvokeError::Forbidden(format!(
                            "'{name}' is a reserved system field"
                        )));
                    }
                    if let Some(o) = &object_owner {
                        if o != caller {
                            return Err(InvokeError::Forbidden(format!(
                                "object is owned by '{o}'; '{caller}' may not write '{name}'"
                            )));
                        }
                    }
                }
            }
        }
        for (name, value) in incoming {
            fresh.insert(name, value);
        }
        // Record the owner on first write (never overwritten; client `$` writes
        // are rejected above, so this is the only writer of `$owner`).
        fresh.entry("$owner".to_string()).or_insert_with(|| caller.to_string());
        // Per-object caps: bound key count and total serialized size so a single
        // object can't grow without limit (review H-sec3).
        if fresh.len() > MAX_OBJECT_KEYS {
            return Err(InvokeError::TooLarge(format!(
                "object would have {} properties; limit is {MAX_OBJECT_KEYS}",
                fresh.len()
            )));
        }
        let bytes: usize = fresh.iter().map(|(k, v)| k.len() + v.len()).sum();
        if bytes > MAX_OBJECT_BYTES {
            return Err(InvokeError::TooLarge(format!(
                "object data is {bytes} bytes; limit is {MAX_OBJECT_BYTES}"
            )));
        }
        self.ctx
            .store
            .put_attrs(object_path, &fresh)
            .map_err(|e| InvokeError::Trap(e.to_string()))
    }

    /// Deploy a verb from its component `wasm` bytes under route id `route`
    /// (e.g. `docs/{id}:wordCount`): validate (compile), enforce the import
    /// allow-list, persist (content-addressed blob + record), and index it.
    pub fn deploy(
        &self,
        route: &str,
        wasm: &[u8],
        opts: DeployOptions,
    ) -> std::result::Result<DeployInfo, DeployError> {
        let DeployOptions {
            kind,
            limits,
            allowed_calls,
            source_media_type,
            policy,
            grant_compose,
            grant_data,
            produces,
        } = opts;
        // Validate + introspect (component or core module).
        let (code, imports) = self.compile_code(wasm)?;
        // Deny-by-default import allow-list (form-appropriate).
        let allowed = match &code {
            VerbCode::Component(_) => check_imports(&imports),
            VerbCode::Module(_) => check_core_imports(&imports),
        };
        if let Err(bad) = allowed {
            return Err(DeployError::DisallowedImport(bad));
        }
        let sha256 = sha256_hex(wasm);
        // A grant can only WITHHOLD a declared capability, never add one.
        let granted_compose = declares_compose(&imports) && grant_compose;
        let granted_data = declares_data(&imports) && grant_data;

        // Preserve any data-property declarations already set for THIS exact
        // route, so re-deploys via replace_code / set_policy don't wipe them
        // (props are managed out-of-band through set_properties).
        let prior_props: Vec<PropertyDefRecord> = self
            .store
            .deployments()
            .ok()
            .and_then(|recs| recs.into_iter().find(|r| r.route == route))
            .map(|r| r.data_properties)
            .unwrap_or_default();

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
            granted_data,
            produces: produces.clone(),
            data_properties: prior_props.clone(),
            imports: imports.clone(),
        };
        self.store.put_blob(&sha256, wasm).map_err(|e| DeployError::Io(e.to_string()))?;
        self.store.put_deployment(&rec).map_err(|e| DeployError::Io(e.to_string()))?;

        // We compiled `code` to validate; warm the lazy cache with it so the
        // first invocation after deploy doesn't recompile (the registry itself
        // only records the form — PERF-C2).
        let form = match code {
            VerbCode::Component(component) => {
                if let Ok(ip) = self.ctx.linker.instantiate_pre(&component) {
                    if let Ok(pre) = PluginObjectComposePre::new(ip) {
                        self.ctx.pre_cache.lock_safe().insert(sha256.clone(), Arc::new(pre));
                    }
                }
                VerbForm::Component
            }
            VerbCode::Module(module) => {
                self.ctx.module_cache.lock_safe().insert(sha256.clone(), module);
                VerbForm::Module
            }
        };

        // Index in memory.
        let (object_path, verb) = split_route(route);
        self.ctx.registry.insert(
            object_path,
            verb,
            DeployedVerb {
                form,
                sha256: sha256.clone(),
                kind,
                limits,
                imports: imports.clone(),
                allowed_calls,
                policy,
                granted_compose,
                granted_data,
                source_media_type: source_media_type.to_string(),
                produces,
                data_properties: prior_props.iter().map(|p| p.to_def()).collect(),
            },
        );
        Ok(DeployInfo { sha256, imports })
    }

    /// Read a verb's declared data properties (the `props` property).
    pub fn verb_props(&self, route: &str) -> Option<Vec<PropertyDefRecord>> {
        let (op, v) = split_route(route);
        self.ctx
            .registry
            .resolve(op, v)
            .map(|dv| dv.data_properties.iter().map(PropertyDefRecord::from_def).collect())
    }

    /// Replace a verb's declared data properties (the `props` property), keeping
    /// its code/policy/etc. Re-persists the record and re-indexes. None if the
    /// verb does not exist.
    pub fn set_properties(
        &self,
        route: &str,
        props: Vec<PropertyDefRecord>,
    ) -> Option<std::result::Result<(), DeployError>> {
        let recs = self.store.deployments().ok()?;
        let mut rec = recs.into_iter().find(|r| r.route == route)?;
        // Reject a property name already declared by a DIFFERENT verb on the same
        // object — otherwise resolution (and the ACL it drives) would depend on
        // registry order (review M-sec1).
        let (op, v) = split_route(route);
        let names: Vec<String> = props.iter().map(|p| p.name.clone()).collect();
        if let Some((name, other)) = self.ctx.registry.property_conflict(op, v, &names) {
            return Some(Err(DeployError::Conflict(format!(
                "property '{name}' is already declared by verb '{other}' on this object"
            ))));
        }
        rec.data_properties = props;
        if let Err(e) = self.store.put_deployment(&rec) {
            return Some(Err(DeployError::Io(e.to_string())));
        }
        let bytes = match self.store.get_blob(&rec.sha256) {
            Ok(Some(b)) => b,
            _ => return Some(Err(DeployError::Io("code blob missing".into()))),
        };
        Some(self.index_record(&rec, &bytes))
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

    /// The resolved verb's declared output media type (`produces`; ADR-0023).
    /// A cheap resolve (no descriptor clone), for the per-invocation response
    /// content type — most verbs have none (review H-perf1).
    pub fn resolve_produces(&self, route: &str) -> Option<String> {
        let (object_path, verb) = split_route(route);
        self.ctx.registry.resolve(object_path, verb).and_then(|dv| dv.produces.clone())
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
        let tenant = principal.label().to_string();
        let (object_path, verb) = split_route(route);
        let dv = self.ctx.registry.resolve(object_path, verb).ok_or(InvokeError::NotFound)?;
        if let Some(req) = required {
            if dv.kind != req {
                return Err(InvokeError::MethodMismatch(dv.kind));
            }
        }
        // Per-tenant quota: fail-closed BEFORE dispatch (C-3).
        if self.quotas.is_exceeded(&tenant) {
            return Err(InvokeError::Quota);
        }
        // Authorization (execute) is enforced uniformly in invoke_core, so it
        // also covers every composed sub-invocation against this caller. The
        // root starts with the full capability grant; attenuation narrows it
        // down the tree (E-3).
        let (result, consumed) = run_tree(&self.ctx, route, dv.limits.fuel, input, principal);
        // Debit the whole tree's compute against the caller's tenant.
        self.quotas.debit(&tenant, consumed);
        result
    }

    /// Like [`invoke`](Self::invoke), but returns `(result, fuel_consumed)` and
    /// does NOT touch quota. The process-isolation worker uses this to run the
    /// tree and report consumption back to the parent, which owns the quota
    /// ledger (the worker's own quota state is fresh and meaningless). Resolution
    /// and the method/kind check still apply; on an early error consumption is 0.
    pub fn invoke_metered(
        &self,
        route: &str,
        required: Option<VerbKind>,
        principal: &Principal,
        input: Vec<u8>,
    ) -> (std::result::Result<Vec<u8>, InvokeError>, u64) {
        let (object_path, verb) = split_route(route);
        let dv = match self.ctx.registry.resolve(object_path, verb) {
            Some(d) => d,
            None => return (Err(InvokeError::NotFound), 0),
        };
        if let Some(req) = required {
            if dv.kind != req {
                return (Err(InvokeError::MethodMismatch(dv.kind)), 0);
            }
        }
        run_tree(&self.ctx, route, dv.limits.fuel, input, principal)
    }
}

/// Establish the shared compute budget (from the root verb's fuel limit) and an
/// empty call stack, run the verb tree as a request root, and return the result
/// plus the total fuel the whole tree consumed.
fn run_tree(
    ctx: &ExecCtx,
    route: &str,
    budget: u64,
    input: Vec<u8>,
    principal: &Principal,
) -> (std::result::Result<Vec<u8>, InvokeError>, u64) {
    let pool = Arc::new(AtomicU64::new(budget));
    let call_stack = Arc::new(Mutex::new(Vec::new()));
    let result = invoke_core(ctx, route, input, &pool, &call_stack, principal, CapSet::all());
    let consumed = budget.saturating_sub(pool.load(Ordering::Relaxed));
    (result, consumed)
}

/// Adopt the `Executor` seam: the protocol layer holds `Arc<dyn Executor>`, so a
/// process/microVM-isolated (ADR-0018) or cloud backend can replace the
/// in-process implementation without touching the HTTP layer. Each method
/// delegates to the inherent implementation above.
impl Executor for WasmtimeExecutor {
    fn deploy(
        &self,
        route: &str,
        wasm: &[u8],
        opts: DeployOptions,
    ) -> std::result::Result<DeployInfo, DeployError> {
        WasmtimeExecutor::deploy(self, route, wasm, opts)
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
    fn resolve_produces(&self, route: &str) -> Option<String> {
        WasmtimeExecutor::resolve_produces(self, route)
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
    fn verb_props(&self, route: &str) -> Option<Vec<PropertyDefRecord>> {
        WasmtimeExecutor::verb_props(self, route)
    }
    fn set_properties(
        &self,
        route: &str,
        props: Vec<PropertyDefRecord>,
    ) -> Option<std::result::Result<(), DeployError>> {
        WasmtimeExecutor::set_properties(self, route, props)
    }
    fn remove(&self, route: &str) -> bool {
        WasmtimeExecutor::remove(self, route)
    }
    fn object_get(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> Option<BTreeMap<String, String>> {
        WasmtimeExecutor::object_get(self, object_path, principal)
    }
    fn object_put(
        &self,
        object_path: &str,
        principal: &Principal,
        incoming: BTreeMap<String, String>,
    ) -> std::result::Result<(), InvokeError> {
        WasmtimeExecutor::object_put(self, object_path, principal, incoming)
    }
    fn quota_exceeded(&self, tenant: &str) -> bool {
        WasmtimeExecutor::quota_exceeded(self, tenant)
    }
    fn quota_debit(&self, tenant: &str, fuel: u64) {
        WasmtimeExecutor::quota_debit(self, tenant, fuel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::{PropAcl, Subject};

    #[test]
    fn clamp_abi_len_bounds_host_allocation() {
        // SEC-C1: negative → 0, never alloc more than guest memory or the ceiling.
        assert_eq!(clamp_abi_len(-1, 1 << 20), 0);
        assert_eq!(clamp_abi_len(i32::MIN, 1 << 20), 0);
        assert_eq!(clamp_abi_len(100, 1 << 20), 100);
        // a hostile huge length is bounded by the guest's actual memory size...
        assert_eq!(clamp_abi_len(i32::MAX, 4096), 4096);
        // ...and by the fixed ceiling when memory is (implausibly) larger.
        assert_eq!(clamp_abi_len(i32::MAX, usize::MAX), MAX_ABI_BYTES);
        assert_eq!(clamp_abi_len(0, 0), 0);
    }

    #[test]
    fn is_component_detects_layer_byte() {
        // \0asm, version=1, layer bytes [6..8]: 0x0000 = core module, 0x0100 wasm-component?
        let core = [0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
        let component = [0x00, 0x61, 0x73, 0x6d, 0x0d, 0x00, 0x01, 0x00];
        assert!(!is_component(&core));
        assert!(is_component(&component));
        // not wasm / too short
        assert!(!is_component(&[0, 1, 2]));
        assert!(!is_component(b"notwasm!"));
    }

    #[test]
    fn declares_compose_detects_capability() {
        assert!(declares_compose(&["rest-act:plugin/compose@0.1.0".to_string()]));
        assert!(declares_compose(&[
            "rest-act:plugin/host".to_string(),
            "rest-act:plugin/compose".to_string(),
        ]));
        assert!(!declares_compose(&["rest-act:plugin/host".to_string()]));
        assert!(!declares_compose(&[]));
    }

    #[test]
    fn capset_intersection_narrows() {
        assert!(CapSet::all().compose);
        assert!(CapSet::all().data);
        let denied = CapSet::all().intersect(CapSet { compose: false, data: false });
        assert!(!denied.compose);
        assert!(!denied.data);
        assert!(CapSet::all().intersect(CapSet::all()).compose);
        assert!(CapSet::all().intersect(CapSet::all()).data);
    }

    #[test]
    fn declares_data_detects_object_import() {
        assert!(declares_data(&["rest-act:plugin/object@0.1.0".to_string()]));
        assert!(!declares_data(&["rest-act:plugin/host@0.1.0".to_string()]));
        assert!(!declares_data(&[]));
    }

    #[test]
    fn addressable_object_path_rejects_reserved_and_malformed() {
        // Addressable object nouns.
        assert!(is_addressable_object_path("things/1"));
        assert!(is_addressable_object_path("a/b/c"));
        assert!(is_addressable_object_path("docs"));
        // Reserved internal namespace + malformed paths (review C1/C2).
        assert!(!is_addressable_object_path(""));
        assert!(!is_addressable_object_path("@shared/vault"));
        assert!(!is_addressable_object_path("@"));
        assert!(!is_addressable_object_path("a//b"));
        assert!(!is_addressable_object_path("a/"));
        assert!(!is_addressable_object_path("/a"));
    }

    fn pdef(name: &str, scope: PropScope, final_: bool, read: Subject, write: Subject) -> PropertyDef {
        PropertyDef {
            name: name.to_string(),
            scope,
            final_,
            ty: None,
            default: None,
            acl: PropAcl { read: vec![read], write: vec![write] },
        }
    }
    fn pmap(p: PropertyDef) -> HashMap<String, PropertyDef> {
        let mut m = HashMap::new();
        m.insert(p.name.clone(), p);
        m
    }

    #[test]
    fn prop_read_honors_reserved_scope_and_acl() {
        let mut instance = BTreeMap::new();
        instance.insert("doc".to_string(), "hi".to_string());
        instance.insert("$owner".to_string(), "alice".to_string());
        let mut shared = BTreeMap::new();
        shared.insert("count".to_string(), "5".to_string());
        let anon = Principal::anonymous();
        let alice = Principal { subject: Some("alice".into()), ..Default::default() };
        let empty: HashMap<String, PropertyDef> = HashMap::new();

        // Undeclared instance property → public read.
        assert_eq!(prop_read(&empty, &anon, "alice", &instance, &shared, "doc").as_deref(), Some("hi"));
        // Reserved system field → never readable.
        assert_eq!(prop_read(&empty, &alice, "alice", &instance, &shared, "$owner"), None);
        // Declared shared, public-read → reads the shared map.
        let sp = pmap(pdef("count", PropScope::Shared, false, Subject::Public, Subject::Owner));
        assert_eq!(prop_read(&sp, &anon, "alice", &instance, &shared, "count").as_deref(), Some("5"));
        // Declared read:owner → owner sees it, non-owner does not.
        let op = pmap(pdef("doc", PropScope::Instance, false, Subject::Owner, Subject::Owner));
        assert_eq!(prop_read(&op, &alice, "alice", &instance, &shared, "doc").as_deref(), Some("hi"));
        assert_eq!(prop_read(&op, &anon, "alice", &instance, &shared, "doc"), None);
    }

    #[test]
    fn prop_write_check_enforces_reserved_scope_acl_final() {
        let instance: BTreeMap<String, String> = BTreeMap::new();
        let mut shared: BTreeMap<String, String> = BTreeMap::new();
        let anon = Principal::anonymous();
        let empty: HashMap<String, PropertyDef> = HashMap::new();

        // Undeclared → allowed, instance-scoped.
        assert!(matches!(prop_write_check(&empty, &anon, "anonymous", &instance, &shared, "x"), Ok(false)));
        // Reserved system field → forbidden.
        assert!(matches!(prop_write_check(&empty, &anon, "anonymous", &instance, &shared, "$owner"), Err(Deny::Forbidden(_))));
        // Declared shared, public-write → Ok(true) (routes to shared).
        let sp = pmap(pdef("count", PropScope::Shared, false, Subject::Public, Subject::Public));
        assert!(matches!(prop_write_check(&sp, &anon, "anonymous", &instance, &shared, "count"), Ok(true)));
        // write:owner, caller is not the owner → forbidden.
        let op = pmap(pdef("k", PropScope::Instance, false, Subject::Public, Subject::Owner));
        assert!(matches!(prop_write_check(&op, &anon, "alice", &instance, &shared, "k"), Err(Deny::Forbidden(_))));
        // final + already present → property-final.
        let fp = pmap(pdef("once", PropScope::Shared, true, Subject::Public, Subject::Public));
        shared.insert("once".to_string(), "set".to_string());
        assert!(matches!(prop_write_check(&fp, &anon, "anonymous", &instance, &shared, "once"), Err(Deny::PropertyFinal(_))));
    }
}
